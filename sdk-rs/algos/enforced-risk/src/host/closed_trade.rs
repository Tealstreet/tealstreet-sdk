//! TS: autoStopClosedTrade.ts (TEAL-1071). Ends an open trade's frozen max loss when its position closes, on
//! accounts whose position list is never proven complete too. Only proof of a close ends it, never time or what
//! was sent from here; the proofs are in the crate's README, "A closed trade's max loss".

use std::collections::BTreeMap;

use serde_json::Value;

use super::maintainer::StoreView;
use super::state::{AutoStopState, HostPosition, frozen_record, side_name};
use crate::types::PositionSide;

/// TS: LIST_SETTLE_MS. A record can be ahead of a list already on its way here.
const LIST_SETTLE_MS: f64 = 2_000.0;
/// TS: ASK_AGAIN_MS.
const ASK_AGAIN_MS: f64 = 15_000.0;
/// TS: ASK_AGAIN_MAX_MS.
const ASK_AGAIN_MAX_MS: f64 = 300_000.0;

/// TS: Watch, by account, symbol and side.
#[derive(Clone, Debug)]
pub(super) struct Watch {
    /// Tells it from a later watch of the same side, so an old answer never settles that one.
    id: u64,
    /// The frozen record it follows, as text: another record is another trade.
    record: String,
    /// When this host first held the record, or last saw its row: only a list asked for after that says anything.
    held_since: f64,
    /// TS: heldAtStart. The record was here before this engine read its first list, so the first complete one counts.
    at_start: bool,
    /// The exchange said so while the list was unread: the record goes at the next look at a loaded one.
    closed: bool,
    /// The last look was at a loaded list.
    read: bool,
    /// The trade's row was in this engine's list.
    seen: bool,
    /// The last loaded list shows no row for the side.
    missing: bool,
    /// A current list showed no row here and nothing proved the trade closed: a row that shows now may be another's.
    unproven: bool,
    /// The list was out of date at the last look.
    out_of_date: bool,
    absent: Option<Absent>,
    /// The last look found no row at all, so the exchange may be asked.
    askable: bool,
    ask_at: f64,
    ask_delay: f64,
    /// Where auto stop loss's own nearest stop for this trade rests, or was last written (TEAL-1162).
    pub(super) last_stop: Option<f64>,
}

/// Since when the side has shown no row on a live connection, and the complete lists known by then.
#[derive(Clone, Debug)]
struct Absent {
    since: f64,
    undated: u64,
    requested_at: Option<f64>,
}

pub(super) type WatchKey = (String, String, &'static str);

/// The store's lists, as [`AutoStopState::follow_closed_trades`] reads them.
pub struct TradesView<'a> {
    pub positions: &'a [HostPosition],
    pub positions_loaded: bool,
    /// [`StoreView::positions_cover`].
    pub positions_cover: &'a dyn Fn(&str) -> bool,
    pub positions_stale: bool,
    pub balance_loaded: bool,
    /// [`lists_live`].
    pub live: bool,
    /// When the read that last proved the list complete was asked for, or earlier.
    pub positions_requested_at: Option<f64>,
    /// Complete lists no request dates, as a stream's, counted.
    pub positions_undated: u64,
    /// A market gone from the list says nothing of its positions.
    pub has_market: &'a dyn Fn(&str) -> bool,
}

/// The private connection is up and neither list is out of date.
pub fn lists_live(private_live: bool, orders_stale: bool, positions_stale: bool) -> bool {
    private_live && !orders_stale && !positions_stale
}

/// One side whose position the exchange itself must be asked for.
#[derive(Clone, Debug, PartialEq)]
pub struct SideAsk {
    pub symbol: String,
    pub side: PositionSide,
    watch: u64,
}

impl SideAsk {
    /// The ask as a TS host hands it back with its answer: `id` is [`Self::id`].
    pub fn with_id(symbol: String, side: PositionSide, id: u64) -> Self {
        SideAsk {
            symbol,
            side,
            watch: id,
        }
    }

    pub fn id(&self) -> u64 {
        self.watch
    }
}

/// TS: SidePositionRead. `Unlisted`: the symbol's rows could not be mapped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidePosition {
    Flat,
    Open,
    Unlisted,
}

fn key_of(account: &str, symbol: &str, side: PositionSide) -> WatchKey {
    (account.to_owned(), symbol.to_owned(), side_name(side))
}

impl Watch {
    fn new(id: u64, record: String, at_start: bool, now: f64) -> Self {
        Watch {
            id,
            record,
            held_since: now,
            at_start,
            closed: false,
            read: false,
            seen: false,
            missing: false,
            unproven: false,
            out_of_date: false,
            absent: None,
            askable: false,
            ask_at: 0.0,
            ask_delay: ASK_AGAIN_MS,
            last_stop: None,
        }
    }

    /// TS: follow. True once the trade is over.
    fn follow(
        &mut self,
        view: &TradesView<'_>,
        symbol: &str,
        side: PositionSide,
        now: f64,
    ) -> bool {
        self.read = true;
        self.askable = false;
        if self.closed {
            return true;
        }
        let stale = view.positions_stale;
        // current again: the wait between reads that failed during the gap ends with it
        if self.out_of_date && !stale {
            (self.ask_at, self.ask_delay) = (0.0, ASK_AGAIN_MS);
        }
        self.out_of_date = stale;
        let rows = || {
            view.positions
                .iter()
                .map(|row| &row.position)
                .filter(|p| p.symbol == symbol && p.side == side)
        };
        if rows().any(|p| p.contracts.is_finite() && p.contracts != 0.0) {
            self.seen = true;
            self.missing = false;
            self.held_since = now;
            self.at_start = false;
            self.absent = None;
            // the exchange is asked at once when the row leaves
            (self.ask_at, self.ask_delay) = (0.0, ASK_AGAIN_MS);
            return false;
        }
        self.missing = true;
        // a row that cannot be read is not a missing one
        if rows().any(|p| p.contracts != 0.0 || p.notional != Some(0.0)) {
            return false;
        }
        let covered = (view.positions_cover)(symbol);
        // TS sideOpen's `false`: a list that covers the market, or a row at zero, on a current one
        let flat = !stale && (covered || rows().next().is_some());
        if self.seen && flat {
            return true;
        }
        // a list on its way before the record was held here may be older than the trade
        let asked_since = view.positions_requested_at.map(|at| at > self.held_since);
        self.at_start &= asked_since != Some(false);
        let landed = self.list_landed(view, covered, now);
        let first = self.at_start && asked_since == Some(true);
        let proven = view.live && covered && (first || landed);
        self.askable = !proven;
        // an out-of-date list may only lack the row: the side is held until it is current
        self.unproven |= !stale && !proven;
        proven
    }

    /// Whether a list that covers the market landed 2 s or more after the side was first seen empty. One with a date must have been
    /// asked for since the record was held.
    fn list_landed(&mut self, view: &TradesView<'_>, covered: bool, now: f64) -> bool {
        let seen = Absent {
            since: now,
            undated: view.positions_undated,
            requested_at: view.positions_requested_at,
        };
        match &mut self.absent {
            Some(absent) if view.live => {
                if covered && now - absent.since >= LIST_SETTLE_MS {
                    return absent.undated != seen.undated
                        || (absent.requested_at != seen.requested_at
                            && seen.requested_at.is_some_and(|at| at > self.held_since));
                }
                *absent = Absent {
                    since: absent.since,
                    ..seen
                };
            }
            absent => *absent = Some(seen),
        }
        false
    }

    /// TS: another engine's rows are no evidence in this one; what is known of the trade itself stays.
    fn on_another_engine(&self, id: u64) -> Self {
        Watch {
            id,
            at_start: true,
            read: false,
            seen: false,
            absent: None,
            askable: false,
            ask_at: 0.0,
            ask_delay: ASK_AGAIN_MS,
            ..self.clone()
        }
    }
}

/// Rust only: what a host knows of its account's open trades that the settings do not say, for the host that
/// takes the account over on a new engine. A page keeps this in its own memory.
#[derive(Clone, Debug, Default)]
pub struct TradeMemory {
    watches: BTreeMap<WatchKey, Watch>,
    /// The trades known to be over whose record the settings still carry: that record, and the side's own now.
    ended: BTreeMap<WatchKey, (Value, Option<Value>)>,
}

impl TradeMemory {
    pub fn is_empty(&self) -> bool {
        self.watches.is_empty() && self.ended.is_empty()
    }
}

impl AutoStopState {
    pub fn trade_memory(&self) -> TradeMemory {
        TradeMemory {
            watches: self.closed_trades.clone(),
            ended: self
                .ended_trades
                .iter()
                .filter_map(|key| {
                    let (account, symbol, side) = key;
                    let of = |frozen| frozen_record(frozen, account, symbol, side).cloned();
                    Some((key.clone(), (of(&self.delivered_frozen)?, of(&self.frozen))))
                })
                .collect(),
        }
    }

    /// Takes on what the account's last host knew, before anything is followed here. A record that changed
    /// since is another trade's.
    pub fn take_on_trades(&mut self, memory: &TradeMemory) {
        for (key, (delivered, ours)) in &memory.ended {
            let (account, symbol, side) = key;
            if frozen_record(&self.frozen, account, symbol, side) == Some(delivered) {
                self.write_frozen(account, symbol, side, ours.clone());
                self.ended_trades.insert(key.clone());
            }
        }
        for (key, watch) in &memory.watches {
            self.last_watch += 1;
            self.closed_trades
                .insert(key.clone(), watch.on_another_engine(self.last_watch));
        }
    }

    /// Whether the account holds an open trade's record: with none there is nothing to follow.
    pub fn has_open_frozen_max_loss(&self, account: &str) -> bool {
        !self.open_frozen_max_losses(account).is_empty()
    }

    /// TS: followClosedTrades, on every frame and before every plan; true when one was dropped. `only` one
    /// symbol where the caller has read no other market.
    pub fn follow_closed_trades(
        &mut self,
        account: &str,
        only: Option<&str>,
        view: &TradesView<'_>,
        now: f64,
    ) -> bool {
        let mut open = self.open_frozen_max_losses(account);
        open.retain(|(symbol, ..)| only.is_none_or(|only| only == symbol));
        // a record gone and written again is another trade, even with the same text
        self.closed_trades.retain(|(owner, symbol, side), _| {
            owner != account
                || only.is_some_and(|only| only != symbol)
                || open
                    .iter()
                    .any(|(held, held_side, _)| held == symbol && side_name(*held_side) == *side)
        });
        // a restarted Hyperliquid engine publishes an empty list before it has read its balance
        let list_read = view.positions_loaded && view.balance_loaded;
        let mut dropped = false;
        for (symbol, side, record) in open {
            let key = key_of(account, &symbol, side);
            let held = self.closed_trades.remove(&key);
            let mut watch = held
                .filter(|watch| watch.record == record)
                .unwrap_or_else(|| {
                    self.last_watch += 1;
                    Watch::new(self.last_watch, record, !list_read, now)
                });
            // an unread list or a market gone from it says nothing: what was seen before it is no longer evidence
            if !list_read || !(view.has_market)(&symbol) {
                watch.read = false;
                watch.seen = false;
                watch.missing = false;
                watch.absent = None;
                watch.askable = false;
                self.closed_trades.insert(key, watch);
                continue;
            }
            if watch.follow(view, &symbol, side, now) {
                self.forget_open_frozen_max_loss(account, &symbol, side);
                dropped = true;
            } else {
                self.closed_trades.insert(key, watch);
            }
        }
        dropped
    }

    /// [`Self::follow_closed_trades`] on the one symbol a pass has read.
    pub(super) fn follow_closed_trades_on(
        &mut self,
        account: &str,
        symbol: &str,
        view: &StoreView<'_>,
        now: f64,
    ) {
        let trades = TradesView {
            positions: view.positions,
            positions_loaded: view.positions_loaded,
            positions_cover: view.positions_cover,
            positions_stale: view.positions_stale,
            balance_loaded: view.balance_loaded,
            live: lists_live(view.private_live, view.orders_stale, view.positions_stale),
            positions_requested_at: view.positions_requested_at,
            positions_undated: view.positions_undated,
            has_market: &|_| view.market.is_some(),
        };
        self.follow_closed_trades(account, Some(symbol), &trades, now);
    }

    /// The sides to ask the exchange about now, each again after 15 s, doubling to 5 min;
    /// [`Self::note_side_answer`] takes each answer. Only for a host that can ask.
    pub fn take_side_asks(&mut self, account: &str, now: f64) -> Vec<SideAsk> {
        self.closed_trades
            .iter_mut()
            .filter(|((owner, ..), watch)| owner == account && watch.askable && now >= watch.ask_at)
            .map(|((_, symbol, side), watch)| {
                watch.ask_at = now + watch.ask_delay;
                watch.ask_delay = (watch.ask_delay * 2.0).min(ASK_AGAIN_MAX_MS);
                SideAsk {
                    symbol: symbol.clone(),
                    side: match *side {
                        "short" => PositionSide::Short,
                        _ => PositionSide::Long,
                    },
                    watch: watch.id,
                }
            })
            .collect()
    }

    /// What the exchange answered an ask; true when it ended the trade. Only `Flat` says anything, also when a
    /// row shows by now or a newer ask went out: it was asked after the record was made, so that row is another
    /// trade's.
    pub fn note_side_answer(&mut self, account: &str, ask: &SideAsk, answer: SidePosition) -> bool {
        let key = key_of(account, &ask.symbol, ask.side);
        let asked_for = |watch: &Watch| {
            watch.id == ask.watch
                && self
                    .open_frozen_max_losses(account)
                    .iter()
                    .any(|(symbol, side, record)| {
                        *symbol == ask.symbol && *side == ask.side && *record == watch.record
                    })
        };
        if answer != SidePosition::Flat || !self.closed_trades.get(&key).is_some_and(asked_for) {
            return false;
        }
        if let Some(watch) = self.closed_trades.get_mut(&key).filter(|watch| !watch.read) {
            watch.closed = true;
            return false;
        }
        self.closed_trades.remove(&key);
        self.forget_open_frozen_max_loss(account, &ask.symbol, ask.side);
        true
    }

    /// When [`Self::take_side_asks`] has the next side to ask about; None while none waits.
    pub fn closed_trades_due(&self, account: &str) -> Option<f64> {
        self.closed_trades
            .iter()
            .filter(|((owner, ..), watch)| owner == account && watch.askable)
            .map(|(_, watch)| watch.ask_at)
            .min_by(f64::total_cmp)
    }

    /// TS: closedTradeUnsettled. The side shows no position, and its open trade is not known to be over.
    pub fn closed_trade_unsettled(&self, account: &str, symbol: &str, side: PositionSide) -> bool {
        self.closed_trades
            .get(&key_of(account, symbol, side))
            .is_some_and(|watch| watch.read && watch.missing)
    }

    /// TS: mayBeNextTrade. The side's record may be a closed trade's, whatever row shows by now: its stops may move
    /// nearer, never farther, until a proof. It ends with the record, not with time.
    pub fn may_be_next_trade(&self, account: &str, symbol: &str, side: PositionSide) -> bool {
        self.closed_trades
            .get(&key_of(account, symbol, side))
            .is_some_and(|watch| !watch.closed && (watch.unproven || (watch.read && watch.missing)))
    }
}
