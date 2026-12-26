//! Which venue read the source's order rows are as fresh as, and which reads
//! may still replace them (docs/plans/RUST_FRAME_FED_READ_COVER.md §4.1).
//!
//! Ordering is by a causal sequence, never wall time: every row change and
//! every accepted read commit advances it, a read records it at its release,
//! and a read whose rows changed after that is refused for them (H8, H10).
//! Send times are kept only for the covers a frame-fed page compares against
//! its fences.
use std::collections::{HashMap, HashSet};

/// A read's release: the row sequence then, its send time on this engine's
/// clock, and the order-lock epoch (a refresh ask is answered only by a read
/// released at or after the epoch it opened).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OrderReadMark {
    pub seq: u64,
    pub sent: f64,
    pub epoch: u64,
}

impl OrderReadMark {
    /// The earlier of two releases: rows from both are as old as the older.
    pub fn earliest(self, other: Self) -> Self {
        Self {
            seq: self.seq.min(other.seq),
            sent: self.sent.min(other.sent),
            epoch: self.epoch.min(other.epoch),
        }
    }
}

/// What one read commit speaks for.
#[derive(Clone, Copy, Debug)]
pub enum OrderReadScope<'a> {
    /// One scope of a complete account read (`key`), whose symbols `in_scope`
    /// selects. The account is complete when every key in `account` has
    /// committed; its cover is the oldest of their sends (H9).
    Account {
        key: &'a str,
        account: &'a [&'a str],
    },
    /// These symbols, and nothing else.
    Symbols(&'a [&'a str]),
}

#[derive(Default)]
pub(crate) struct Covers {
    causal: Vec<CausalCover>,
    last_mutation: u64,
    /// Advanced by every row change and accepted read commit.
    clock: u64,
    /// The sequence of the last full row replacement (every symbol changed).
    full: u64,
    /// The sequence of each symbol's last row change. Never removed: a symbol
    /// whose rows are gone keeps the proof that refuses an older read.
    symbols: HashMap<Box<str>, u64>,
    /// The sequence and send of each account scope's last accepted commit.
    scopes: HashMap<Box<str>, (u64, f64)>,
    /// The oldest accepted send across the declared account scopes.
    account: Option<f64>,
    /// Per-symbol reads newer than `account`.
    symbol_sent: HashMap<Box<str>, f64>,
}

struct CausalCover {
    epoch: u64,
    retain_until: f64,
    token: String,
    requested: Option<HashSet<Box<str>>>,
    scopes: HashSet<Box<str>>,
    account: bool,
    symbols: HashSet<Box<str>>,
}

impl Covers {
    #[cfg(feature = "order-locks")]
    pub(crate) fn set_token(
        &mut self,
        epoch: u64,
        token: String,
        requested: Option<&[String]>,
        now: f64,
    ) -> bool {
        if requested
            .is_some_and(|symbols| symbols.is_empty() || symbols.iter().any(String::is_empty))
            || token.len() != 49
            || !token.as_bytes().iter().enumerate().all(|(index, byte)| {
                if matches!(index, 8 | 13 | 18 | 23 | 36) {
                    *byte == b'-'
                } else {
                    byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()
                }
            })
        {
            return false;
        }
        self.causal.retain(|cover| cover.retain_until > now);
        let requested = requested.map(|symbols| {
            symbols
                .iter()
                .map(|symbol| symbol.as_str().into())
                .collect()
        });
        if let Some(cover) = self.causal.iter().find(|cover| cover.token == token) {
            return cover.requested == requested;
        }
        if self.causal.len() >= 64 {
            return false;
        }
        self.causal.push(CausalCover {
            epoch,
            retain_until: now + 4. * crate::engine::ORDERS_REFRESH_DEADLINE_MS,
            token,
            requested,
            scopes: HashSet::new(),
            account: false,
            symbols: HashSet::new(),
        });
        true
    }

    pub(crate) fn causal_covers(
        &self,
        now: f64,
    ) -> impl Iterator<Item = (&str, bool, impl Iterator<Item = &str>)> {
        self.causal
            .iter()
            .rev()
            .filter(move |cover| {
                cover.retain_until > now && (cover.account || !cover.symbols.is_empty())
            })
            .map(|cover| {
                let requested = cover.requested.as_ref();
                let from_account = cover.account.then_some(requested).flatten();
                let symbols = from_account
                    .into_iter()
                    .flatten()
                    .map(|symbol| &**symbol)
                    .chain(
                        cover
                            .symbols
                            .iter()
                            .filter(move |_| !cover.account)
                            .map(|symbol| &**symbol),
                    );
                (
                    cover.token.as_str(),
                    cover.account && requested.is_none(),
                    symbols,
                )
            })
    }

    #[cfg(feature = "order-locks")]
    pub(crate) fn last_mutation(&self) -> u64 {
        self.last_mutation
    }

    #[cfg(feature = "order-locks")]
    pub(crate) fn symbol_revision(&self, symbol: &str) -> u64 {
        self.symbols
            .get(symbol)
            .copied()
            .unwrap_or_default()
            .max(self.full)
    }

    /// The sequence a read released now records.
    pub(crate) fn sequence(&self) -> u64 {
        self.clock
    }

    pub(crate) fn mutated_all(&mut self) {
        self.clock += 1;
        self.full = self.clock;
        self.last_mutation = self.clock;
        for cover in &mut self.causal {
            cover.scopes.clear();
            cover.account = false;
            cover.symbols.clear();
        }
    }

    /// Every row is gone and nothing proves anything: covers start over, while
    /// the sequence and provenance keep refusing reads released before this.
    pub(crate) fn reset(&mut self) {
        self.causal.clear();
        self.mutated_all();
        self.scopes.clear();
        self.account = None;
        self.symbol_sent.clear();
    }

    /// Symbols whose rows changed after `read` was released, rows or not.
    pub(crate) fn changed_after(&self, read: OrderReadMark) -> impl Iterator<Item = &str> {
        self.symbols
            .iter()
            .filter(move |(_, seq)| **seq > read.seq)
            .map(|(symbol, _)| &**symbol)
    }

    pub(crate) fn mutated(&mut self, symbol: &str) {
        self.clock += 1;
        self.stamp(symbol, self.clock);
        self.last_mutation = self.clock;
        for cover in &mut self.causal {
            cover.symbols.remove(symbol);
            // Membership may depend on the venue's account partitions.
            cover.scopes.clear();
            cover.account = false;
        }
    }

    fn stamp(&mut self, symbol: &str, seq: u64) {
        match self.symbols.get_mut(symbol) {
            Some(held) => *held = seq,
            None => {
                self.symbols.insert(symbol.into(), seq);
            }
        }
    }

    /// Whether `symbol`'s rows changed after `read` was released.
    fn changed_since(&self, symbol: &str, read: OrderReadMark) -> bool {
        self.full > read.seq || self.symbols.get(symbol).is_some_and(|seq| *seq > read.seq)
    }

    /// The rows a read may replace, and its refusals, decided before anything
    /// changes. An account scope committed after this read refuses all of it.
    pub(crate) fn admit<'o>(
        &self,
        read: OrderReadMark,
        scope: OrderReadScope<'_>,
        symbols: impl Iterator<Item = &'o str>,
    ) -> Admission {
        let whole_scope_newer = match scope {
            OrderReadScope::Account { key, .. } => {
                self.full > read.seq || self.scopes.get(key).is_some_and(|(seq, _)| *seq > read.seq)
            }
            // Membership is unknown here: any later account commit may cover it.
            OrderReadScope::Symbols(_) => {
                self.full > read.seq || self.scopes.values().any(|(seq, _)| *seq > read.seq)
            }
        };
        let mut refused: Vec<String> = Vec::new();
        for symbol in symbols {
            if (whole_scope_newer || self.changed_since(symbol, read))
                && !refused.iter().any(|known| known == symbol)
            {
                refused.push(symbol.to_owned());
            }
        }
        Admission {
            whole_scope_refused: whole_scope_newer,
            refused,
        }
    }

    /// Record an accepted commit: the symbols it wrote (changed or not, so an
    /// older read is refused against them), and the cover it proves. A scope
    /// with any refused symbol proves no account cover. Returns whether the
    /// account cover is now known.
    pub(crate) fn committed(
        &mut self,
        read: OrderReadMark,
        scope: OrderReadScope<'_>,
        written: &[String],
        clean: bool,
        unproven: &[String],
    ) -> bool {
        self.clock += 1;
        let revision = self.clock;
        for symbol in written {
            self.stamp(symbol, revision);
        }
        for cover in &mut self.causal {
            let after_ask = read.epoch >= cover.epoch;
            match scope {
                OrderReadScope::Account { key, account } => {
                    if after_ask && clean {
                        cover.scopes.insert(key.into());
                    } else {
                        cover.scopes.remove(key);
                        cover.symbols.clear();
                    }
                    cover.account = account.iter().all(|key| cover.scopes.contains(*key));
                }
                OrderReadScope::Symbols(symbols) => {
                    for symbol in symbols {
                        if cover
                            .requested
                            .as_ref()
                            .is_some_and(|asked| !asked.contains(*symbol))
                        {
                            continue;
                        }
                        if after_ask
                            && !unproven.iter().any(|row| row.is_empty() || row == symbol)
                            && (written.iter().any(|row| row == symbol)
                                || self.symbols.get(*symbol).is_none_or(|seq| *seq <= read.seq))
                        {
                            cover.symbols.insert((*symbol).into());
                        } else {
                            cover.symbols.remove(*symbol);
                            cover.account = false;
                            cover.scopes.clear();
                        }
                    }
                }
            }
        }
        match scope {
            OrderReadScope::Account { key, account } => {
                // Even refused in part, the scope's commit is newer than any
                // read released before it.
                let sent = if clean {
                    read.sent
                } else {
                    self.scopes
                        .get(key)
                        .map_or(f64::NEG_INFINITY, |(_, sent)| *sent)
                };
                self.scopes.insert(key.into(), (revision, sent));
                let mut oldest = f64::INFINITY;
                for key in account {
                    match self.scopes.get(*key) {
                        Some((_, sent)) if sent.is_finite() => oldest = oldest.min(*sent),
                        _ => return self.account.is_some(),
                    }
                }
                if self.account.is_none_or(|current| oldest > current) {
                    self.account = Some(oldest);
                    self.symbol_sent.retain(|_, sent| *sent > oldest);
                }
                true
            }
            OrderReadScope::Symbols(symbols) => {
                let unmapped_row = unproven.iter().any(String::is_empty);
                for symbol in symbols {
                    if unmapped_row || unproven.iter().any(|u| u == symbol) {
                        continue;
                    }
                    if written.iter().any(|w| w == symbol) || !self.changed_since(symbol, read) {
                        let sent = self
                            .symbol_sent
                            .entry((*symbol).into())
                            .or_insert(read.sent);
                        *sent = sent.max(read.sent);
                    }
                }
                if let Some(account) = self.account {
                    self.symbol_sent.retain(|_, sent| *sent > account);
                }
                self.account.is_some()
            }
        }
    }

    pub(crate) fn account(&self) -> Option<f64> {
        self.account
    }

    pub(crate) fn symbol_covers(&self) -> impl Iterator<Item = (&str, f64)> {
        self.symbol_sent
            .iter()
            .map(|(symbol, sent)| (&**symbol, *sent))
    }

    /// Whether any cover exists to send beside ORDERS.
    pub(crate) fn any(&self) -> bool {
        self.account.is_some() || !self.symbol_sent.is_empty()
    }

    /// The cover for one symbol: its own read, or the account's.
    #[cfg(test)]
    pub(crate) fn cover(&self, symbol: &str) -> Option<f64> {
        let own = self.symbol_sent.get(symbol).copied();
        match (self.account, own) {
            (Some(account), Some(own)) => Some(account.max(own)),
            (account, own) => account.or(own),
        }
    }
}

pub(crate) struct Admission {
    pub whole_scope_refused: bool,
    pub refused: Vec<String>,
}
