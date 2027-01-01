//! `close`: sends each leg, then proves the full ones gone (TEAL-1180). Twin of cli-core's
//! `CloseCommand.ts` and `confirmClosed.ts`: same proof, same words.
use super::{Adapter, Host, nuke::FreshRead};
use crate::{message_of, outcome::call_outcome, placement::nearest, protection, rows};
use safe_cex_algos::executor::{Instant, sleep_ms};
use safe_cex_engine::model::{MarginType, PositionSide, SecondPosition};
use serde_json::{Value, json};
use std::{future::Future, pin::pin, task::Poll};

const CONFIRM_MS: f64 = 5_000.;
const POLL_MS: u64 = 100;
const READ_AGAIN_MS: u64 = 500;
/// When a fresh read still out is given up: Bitget holds one for up to 5 s after a fill.
pub(super) const READ_LIMIT_MS: f64 = 10_000.;

/// A full close the exchange accepted.
struct Sent {
    symbol: String,
    side: String,
    /// The closed position's margin mode, if the exchange held a second one on that side.
    margin: Option<MarginType>,
    before: f64,
    /// What a current position list last showed; `None` when nothing proved it.
    proven: Option<f64>,
}
impl Sent {
    fn size_in<'a>(&self, rows: impl Iterator<Item = (&'a str, &'a str, f64)>) -> f64 {
        rows.filter(|(symbol, side, _)| *symbol == self.symbol && *side == self.side)
            .map(|(_, _, contracts)| contracts.abs())
            .sum()
    }
    fn still_open(&self, stored: f64, step: f64) -> String {
        let name = format!("{} {}", self.symbol, self.side);
        match self.proven {
            Some(size) if size < self.before => format!(
                "Your {name} is only partly closed: {} of {} is still open.",
                amount(size, step),
                amount(self.before, step)
            ),
            Some(size) if size > self.before => format!(
                "Your {name} is still open, and larger than before: {}, up from {}.",
                amount(size, step),
                amount(self.before, step)
            ),
            Some(size) => format!(
                "The close for {name} was accepted, but we haven’t seen it fill. {} may still be open.",
                amount(size, step)
            ),
            None => format!(
                "The close for {name} was placed, but isn’t confirmed yet. {} may still be open.",
                if stored > 0. {
                    amount(stored, step)
                } else {
                    "It".into()
                }
            ),
        }
    }
}
fn side_text(side: PositionSide) -> &'static str {
    match side {
        PositionSide::Long => "long",
        PositionSide::Short => "short",
    }
}
fn margin_text(mode: MarginType) -> &'static str {
    match mode {
        MarginType::Cross => "cross",
        MarginType::Isolated => "isolated",
    }
}
/// What is left can be smaller than one step: never call it 0.
fn amount(value: f64, step: f64) -> String {
    let rounded = if step > 0. {
        nearest(value, step)
    } else {
        value
    };
    (if rounded > 0. { rounded } else { value }).to_string()
}

const UNCONFIRMED: &str = "but the position list couldn't be confirmed, so";

/// What one command's closes came to. A leg is attempted once, however it ends.
#[derive(Default)]
struct Closes {
    attempted: Vec<(String, String)>,
    /// The accepted full closes, one per leg.
    sent: Vec<Sent>,
    full: usize,
    placed: usize,
    ids: Vec<Value>,
    cuts: Vec<String>,
    /// The positions behind fully closed ones, which the closes did not touch. After a partial close the
    /// listed one still stands for both.
    others: Vec<SecondPosition>,
    failures: Vec<(String, Value)>,
}
impl Closes {
    fn tried(&self, symbol: &str, side: &str) -> bool {
        let mut attempted = self.attempted.iter();
        attempted.any(|(s, tried)| s == symbol && tried == side)
    }
    fn tried_on(&self, symbol: &str) -> usize {
        let legs = ["long", "short"].into_iter();
        legs.filter(|side| self.tried(symbol, side)).count()
    }
    /// Of the legs that needed the exchange's answer, refuses each one it gave no size for, and each
    /// of the `plain` ones now on the other side.
    fn hold_back(
        &mut self,
        answer: &Result<FreshRead, Value>,
        listed: &[&Value],
        plain: &[&Value],
    ) {
        for (symbol, side) in listed.iter().map(|position| leg_of(position)) {
            let cause = match answer {
                Err(error) => message_of(error).trim_end_matches('.'),
                Ok(read) if read.skipped.iter().any(|skipped| skipped == symbol) => {
                    "the exchange’s answer left it out"
                }
                Ok(_) => {
                    let was = || {
                        plain
                            .iter()
                            .map(|p| leg_of(p))
                            .filter(|leg| leg.0 == symbol)
                    };
                    let kept = was().any(|leg| listed.iter().any(|p| leg_of(p) == leg));
                    if was().next().is_some() && !kept {
                        let now = format!(
                            "Your {symbol} position is now {side}, so the close wasn’t sent."
                        );
                        self.refuse(symbol, side, now);
                    }
                    continue;
                }
            };
            let message =
                format!("Couldn’t read your {symbol} position, so the close wasn’t sent: {cause}.");
            self.refuse(symbol, side, message);
        }
    }
    fn refuse(&mut self, symbol: &str, side: &str, message: String) {
        if self.tried(symbol, side) {
            return;
        }
        let error = json!({"message":message,"outcome":"notSent"});
        self.attempted.push((symbol.into(), side.into()));
        self.failures.push((symbol.into(), error));
    }
    /// The answer when every leg was refused and nothing sent.
    fn nothing_sent(&self) -> Value {
        let mut said: Vec<_> = self.failures.iter().map(|f| message_of(&f.1)).collect();
        said.dedup();
        json!({"message":said.join(" "),"outcome":"notSent"})
    }
    /// One leg can be two rows, such as cross and isolated: they close as one.
    fn accepted_full(&mut self, symbol: &str, side: &str, margin: Option<MarginType>, before: f64) {
        self.full += 1;
        let mut sent = self.sent.iter_mut();
        match sent.find(|close| close.symbol == symbol && close.side == side) {
            Some(close) => close.before += before,
            None => self.sent.push(Sent {
                symbol: symbol.into(),
                side: side.into(),
                margin,
                before,
                proven: None,
            }),
        }
    }
}
fn not_sent(error: &Value) -> bool {
    call_outcome(error) == "notSent"
}
/// The symbol and side of a position row.
fn leg_of(position: &Value) -> (&str, &str) {
    let text = |field: &str| position[field].as_str().unwrap_or_default();
    (text("symbol"), text("side"))
}

impl Adapter {
    /// `args`: what the close covers, `{symbols, side, size}` from `protection::close`.
    pub(super) async fn run_close(&self, args: &Value) -> Result<Value, Value> {
        let scope = &args[0];
        let named: Option<Vec<&str>> = scope["symbols"]
            .as_array()
            .map(|symbols| symbols.iter().filter_map(Value::as_str).collect());
        let (side, sized) = (
            scope["side"].as_str().unwrap_or_default(),
            !scope["size"].is_null(),
        );
        // As it was before the send: a fill can clear the flag.
        let complete = self.list_complete();
        let stale = self.list_stale();
        let mut closes = Closes::default();
        let listed = protection::close_targets(scope, &self.snapshot());
        // Symbols whose listed rows may not be the whole answer: none, one leg where there can be
        // two, or any from an out-of-date list, where even the side can have changed.
        let unsure: Vec<&str> = named
            .iter()
            .flatten()
            .copied()
            .filter(|symbol| {
                if stale {
                    return true;
                }
                let mut rows = listed.iter().filter(|p| p["symbol"] == *symbol);
                let Some(first) = rows.next() else {
                    return true;
                };
                side.is_empty()
                    && first["positionMode"] != "oneway"
                    && rows.all(|row| row["side"] == first["side"])
            })
            .collect();
        let look = named.is_none() || !unsure.is_empty();
        let waiting: Vec<_> = listed.iter().filter(|p| self.needs_list(p)).collect();
        let part = scope["size"]
            .as_str()
            .is_some_and(|size| !protection::whole_position(size));
        let mut read = None;
        if !waiting.is_empty() || look && sized && (named.is_some() || stale) {
            // A second leg makes a partial close ambiguous, and an old size makes it wrong, so those look first.
            let answer = self.current_list(complete).await;
            let listed = protection::close_targets(scope, &self.snapshot());
            let plain = |p: &Value| waiting.iter().any(|w| w["symbol"] == p["symbol"]);
            let asked = listed
                .iter()
                .filter(|p| part && stale || plain(p) || self.needs_list(p));
            closes.hold_back(&answer, &asked.collect::<Vec<_>>(), &waiting);
            let held = !closes.failures.is_empty();
            if held && named.is_some() {
                return Err(closes.nothing_sent());
            }
            if let Some(message) = protection::ambiguous_close(scope, &listed) {
                return Err(json!({"message":message,"outcome":"notSent"}));
            }
            // Without an answer that leaves a symbol out, the refusals say all there is to say.
            let told = !answer.as_ref().is_ok_and(|read| !read.skipped.is_empty());
            read = answer.ok();
            self.close_listed(listed, scope, &mut closes).await;
            if held && told && closes.placed == 0 && closes.failures.iter().all(|f| not_sent(&f.1))
            {
                return Err(closes.nothing_sent());
            }
        } else {
            // The listed ones never wait for the read, which may show positions the store didn't have.
            self.close_listed(listed, scope, &mut closes).await;
            if look && (named.is_none() || closes.placed > 0 || closes.failures.is_empty()) {
                read = self.current_list(complete).await.ok();
                let listed = protection::close_targets(scope, &self.snapshot());
                self.close_listed(listed, scope, &mut closes).await;
            }
        }
        if named.is_some()
            && closes.placed == 0
            && let Some((_, error)) = closes.failures.first_mut()
        {
            let cuts: String = closes.cuts.iter().map(|cut| format!("{cut}\n")).collect();
            error["message"] = json!(format!("{cuts}{}", message_of(error)));
            return Err(error.take());
        }
        // The exchange's latest answer counts: it can prove what an earlier read could not.
        read = self.confirm_closed(&mut closes.sent).await.or(read);

        // Rows only the read has were not closed, so they leave their symbol unproven.
        let left: Option<Vec<&str>> = read.as_ref().map(|read| {
            let open = read.open.iter().filter(|row| {
                row.contracts != 0.
                    && protection::close_covers(scope, &row.symbol, &row.side)
                    && !closes.tried(&row.symbol, &row.side)
            });
            let open = open.map(|row| row.symbol.as_str());
            open.chain(read.skipped.iter().map(String::as_str))
                .collect()
        });
        let words = |head: &str| {
            if side.is_empty() {
                head.into()
            } else {
                format!("{head}{side} ")
            }
        };
        let (mut unproven, mut none) = (String::new(), String::new());
        if named.is_some() {
            let on = |tried: usize, proven: bool| {
                let symbols = unsure.iter().filter(|symbol| {
                    closes.tried_on(symbol) == tried
                        && left.as_ref().is_some_and(|left| !left.contains(symbol)) == proven
                });
                symbols.copied().collect::<Vec<_>>().join(", ")
            };
            let (flat, unlisted, one_leg) = (on(0, true), on(0, false), on(1, false));
            let mut notes = Vec::new();
            if !flat.is_empty() {
                none = format!("{}position on {flat}", words("No open "));
                if closes.attempted.is_empty() {
                    notes.push(none.clone());
                }
            }
            if !unlisted.is_empty() {
                notes.push(format!(
                    "{}position is listed on {unlisted}, {UNCONFIRMED} one may still be open",
                    words("No ")
                ));
            }
            if side.is_empty() && !one_leg.is_empty() {
                notes.push(format!("Only one side is listed on {one_leg}, {UNCONFIRMED} the other may still be open"));
            }
            if notes.len() > usize::from(closes.attempted.is_empty() && !none.is_empty()) {
                unproven = notes.join(". ");
            }
        } else if left.as_ref().is_none_or(|left| !left.is_empty()) {
            unproven = if closes.attempted.is_empty() {
                format!(
                    "{}positions are listed, {UNCONFIRMED} one may still be open",
                    words("No ")
                )
            } else {
                format!(
                    "This covers only the listed positions. The position list couldn't be confirmed, so {}position may still be open",
                    words("another ")
                )
            };
        } else if closes.attempted.is_empty() {
            none = format!("{}positions", words("No open "));
        }
        if closes.attempted.is_empty() {
            return if unproven.is_empty() {
                Ok(json!({"summary":none}))
            } else {
                Err(json!({
                    "message":format!("{unproven}. Nothing was closed. Check your positions."),
                    "outcome":"unknown"
                }))
            };
        }
        self.settle(closes, named.is_none(), side, &unproven, none)
    }

    /// Sends one close per listed leg not attempted yet. Named legs stop at a refusal; a sweep goes on.
    async fn close_listed(&self, mut listed: Vec<Value>, scope: &Value, closes: &mut Closes) {
        // Filtered before the first send: one leg can be two rows.
        listed.retain(|position| {
            let (symbol, side) = leg_of(position);
            !closes.tried(symbol, side)
        });
        for position in &listed {
            let (symbol, side) = leg_of(position);
            closes.attempted.push((symbol.into(), side.into()));
            if !scope["symbols"].is_null() && !closes.failures.is_empty() {
                let skipped = json!({"message":"not sent","outcome":"notSent"});
                closes.failures.push((symbol.into(), skipped));
                continue;
            }
            // Before the send: the other position is listed once this one is gone.
            let other = self.other_position(position);
            let named = |mode| position["marginType"] == margin_text(mode);
            let margin = [MarginType::Cross, MarginType::Isolated]
                .into_iter()
                .find(|mode| other.is_some() && named(*mode));
            // In one-way mode it can be on the other side, which a sweep closes next.
            closes.others.retain(|p| {
                p.symbol != symbol || side_text(p.side) != side || !named(p.margin_type)
            });
            let leg = protection::prepare_close(position, scope["size"].as_str(), &self.snapshot())
                .map_err(|message| json!({"message":message,"outcome":"notSent"}));
            let placement = match leg {
                Ok(leg) => {
                    closes.cuts.extend(leg.cut);
                    self.place_close(leg.order).await.map(|ids| (ids, leg.full))
                }
                Err(error) => Err(error),
            };
            match placement {
                Ok((ids, full)) => {
                    closes.placed += 1;
                    closes.ids.extend(ids);
                    if full {
                        let before = position["contracts"].as_f64().unwrap_or(0.).abs();
                        closes.accepted_full(symbol, side, margin, before);
                        closes.others.extend(other);
                    }
                }
                Err(error) => closes.failures.push((symbol.into(), error)),
            }
        }
    }

    /// The one answer: a success only when nothing was refused, is still open or may be missing.
    fn settle(
        &self,
        closes: Closes,
        global: bool,
        side: &str,
        unproven: &str,
        none: String,
    ) -> Result<Value, Value> {
        let Closes {
            sent,
            full,
            placed,
            mut ids,
            cuts: mut said,
            others,
            failures,
            ..
        } = closes;
        for (symbol, error) in &failures {
            said.push(format!("{symbol}: {}", message_of(error)));
            let partial = error["partialOrderIds"].as_array();
            ids.extend(partial.into_iter().flatten().cloned());
        }
        let failed = !failures.is_empty() || !sent.is_empty();
        if !failed {
            let label = if side.is_empty() { "open" } else { side };
            said.push(match (global, full == placed) {
                (true, true) => format!("Closed {placed} {label} position(s)"),
                (true, false) => {
                    format!("Partial close placed on {placed} {label} position(s)")
                }
                (false, false) => "Partial close placed".into(),
                (false, true) if unproven.is_empty() => "Positions closed".into(),
                (false, true) => format!("Closed {placed} listed position(s)"),
            });
        }
        said.extend(others.iter().map(|other| self.still_open_text(other)));
        if !none.is_empty() {
            said.push(none);
        }
        if !failed && unproven.is_empty() {
            return Ok(json!({"summary":said.join("\n")}));
        }
        let outcomes: Vec<_> = failures.iter().map(|(_, e)| call_outcome(e)).collect();
        let unknown = outcomes.iter().filter(|o| **o == "unknown").count();
        let mut parts = Vec::new();
        if !unproven.is_empty() {
            parts.push(format!("{unproven}."));
        }
        if outcomes.len() > unknown {
            parts.push(format!(
                "{} position(s) not closed.",
                outcomes.len() - unknown
            ));
        }
        if unknown > 0 {
            parts.push(format!(
                "{unknown} position(s) not confirmed and may still be open."
            ));
        }
        if !sent.is_empty() {
            let store = self.snapshot();
            parts.extend(sent.iter().map(|close| {
                let market = rows(&store, "markets")
                    .iter()
                    .find(|m| m["symbol"] == close.symbol.as_str());
                let step = market.map_or(0., |m| m["precision"]["amount"].as_f64().unwrap_or(0.));
                close.still_open(self.stored(close), step)
            }));
            parts.push("Check your positions before trying again.".into());
        } else if !unproven.is_empty() {
            parts.push("Check your positions.".into());
        }
        said.push(parts.join(" "));
        let outcome = if unknown > 0 || !sent.is_empty() || !unproven.is_empty() {
            "unknown"
        } else if placed > 0 || outcomes.contains(&"rejected") {
            "rejected"
        } else {
            "notSent"
        };
        let mut error = json!({"message":said.join("\n"),"outcome":outcome});
        if placed > 0 {
            error["partialOrderCount"] = json!(placed.max(ids.len()));
        }
        if !ids.is_empty() {
            error["partialOrderIds"] = json!(ids);
        }
        Err(error)
    }

    async fn place_close(&self, order: Value) -> Result<Vec<Value>, Value> {
        #[cfg(not(target_arch = "wasm32"))]
        self.check_action()?;
        if self.cx.scope.is_disposed() {
            return Err(json!({"message":"EXEC scope is disposed","outcome":"notSent"}));
        }
        match self.nuke_command("placeOrder", json!([order])).await? {
            Value::Array(ids) if ids.iter().all(Value::is_string) => Ok(ids),
            _ => Err(
                json!({"message":"The exchange reply didn’t confirm this order. Check your open orders before trying again.","outcome":"unknown"}),
            ),
        }
    }

    /// Acceptance is not a close: waits until one read shows every side flat, and leaves in `sent`
    /// what is not proven gone. A side seen flat before is asked again with the others. Returns the
    /// last list the exchange answered.
    async fn confirm_closed(&self, sent: &mut Vec<Sent>) -> Option<FreshRead> {
        let mut latest = None;
        let started = Instant::now();
        let elapsed = || started.elapsed().as_secs_f64() * 1000.;
        let gone = |close: &Sent| close.proven == Some(0.);
        while !sent.iter().all(gone) && !self.cx.scope.is_disposed() {
            let last = elapsed() >= CONFIRM_MS || self.past_deadline();
            // Until the store shows them gone, a read could only repeat that they are open.
            let looks_closed = sent
                .iter()
                .all(|close| gone(close) || self.stored(close) == 0.);
            if looks_closed || last {
                let read = self.prove(sent, READ_LIMIT_MS - elapsed()).await;
                latest = read.or(latest);
            }
            if last {
                break;
            }
            if !sent.iter().all(gone) {
                sleep_ms(if looks_closed { READ_AGAIN_MS } else { POLL_MS }).await;
            }
        }
        sent.retain(|close| !gone(close));
        latest
    }

    /// The private stream dropped and the positions were not listed since: the rows are old.
    fn list_stale(&self) -> bool {
        let store = self.cx.port.store();
        store.loaded.is_some_and(|loaded| loaded.positions_stale)
    }

    /// The engine keeps `positions_complete` through a gap, so an out-of-date list needs its own check.
    pub(super) fn list_complete(&self) -> bool {
        let store = self.cx.port.store();
        store
            .loaded
            .is_some_and(|loaded| loaded.positions_complete && !loaded.positions_stale)
    }

    /// This row's close must not be sized from an out-of-date list. Its market takes no reduce-only
    /// order, so the close is a plain one: past the position's size it opens the other side.
    pub(super) fn needs_list(&self, position: &Value) -> bool {
        if !self.list_stale() || !self.cx.port.capabilities().fresh_positions {
            return false;
        }
        let store = self.cx.port.store();
        let market = position["symbol"]
            .as_str()
            .and_then(|s| store.markets.get(s));
        market.is_none_or(|market| !market.reduce_only_market)
    }

    /// Proof of what is open now, or why there is none. Where the venue can be asked, only a read issued now
    /// counts, never the engine's `complete` flag; the store has its rows afterwards.
    async fn current_list(&self, complete: bool) -> Result<FreshRead, Value> {
        if !self.cx.port.capabilities().fresh_positions {
            let list = complete.then(|| FreshRead {
                skipped: Vec::new(),
                open: Vec::new(),
            });
            return list.ok_or_else(|| json!({"message":"the position list is out of date"}));
        }
        self.fresh_read(READ_LIMIT_MS).await
    }

    /// The exchange's answer, or an error when it failed or `ms` or the action's deadline came first.
    pub(super) async fn fresh_read(&self, ms: f64) -> Result<FreshRead, Value> {
        let started = Instant::now();
        let mut read = pin!(self.read_fresh_positions());
        loop {
            let left = (ms - started.elapsed().as_secs_f64() * 1000.).ceil();
            #[cfg(not(target_arch = "wasm32"))]
            self.check_action()?;
            if left <= 0. {
                return Err(json!({"message":"the exchange didn’t answer in time"}));
            }
            if let Some(answer) = within(read.as_mut(), POLL_MS.min(left as u64)).await {
                return answer;
            }
        }
    }

    /// Reads a complete current list: one issued now, or the store with the engine's own proof
    /// where the venue has no such read. A resync empties the store without anything closing.
    /// Returns the read, which also proves what else is open; a store proven only now does not.
    async fn prove(&self, left: &mut [Sent], wait_ms: f64) -> Option<FreshRead> {
        if !self.cx.port.capabilities().fresh_positions {
            let complete = self.list_complete();
            for close in left {
                close.proven = complete.then(|| self.stored(close));
            }
            return None;
        }
        let read = self.fresh_read(wait_ms).await.ok();
        for close in left {
            close.proven = read
                .as_ref()
                .filter(|read| !read.skipped.contains(&close.symbol))
                .map(|read| {
                    if self.lists_other(close) {
                        return 0.;
                    }
                    close.size_in(
                        read.open
                            .iter()
                            .map(|r| (r.symbol.as_str(), r.side.as_str(), r.contracts)),
                    )
                });
        }
        read
    }

    /// The second position behind this row, which has its ID.
    fn other_position(&self, position: &Value) -> Option<SecondPosition> {
        let store = self.cx.port.store();
        let mut second = store.second_positions.iter();
        second.find(|p| position["id"] == *p.id).cloned()
    }

    fn still_open_text(&self, other: &SecondPosition) -> String {
        let store = self.cx.port.store();
        let market = store.markets.get(&other.symbol);
        format!(
            "Your other {} {} position ({}, {}) is still open.",
            other.symbol,
            side_text(other.side),
            margin_text(other.margin_type),
            amount(other.contracts, market.map_or(0., |m| m.precision.amount))
        )
    }

    /// The closed position is gone and the second one on its market and side has taken its place.
    fn lists_other(&self, close: &Sent) -> bool {
        let store = self.cx.port.store();
        let mut rows = store
            .positions
            .iter()
            .filter(|p| p.symbol == close.symbol && side_text(p.side) == close.side)
            .peekable();
        rows.peek().is_some()
            && rows.all(|p| {
                close.margin.is_some() && p.margin_type.is_some() && p.margin_type != close.margin
            })
    }

    fn stored(&self, close: &Sent) -> f64 {
        if self.lists_other(close) {
            return 0.;
        }
        let store = self.cx.port.store();
        close.size_in(
            store
                .positions
                .iter()
                .map(|p| (p.symbol.as_str(), side_text(p.side), p.contracts)),
        )
    }

    fn past_deadline(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        return self.check_action().is_err();
        #[cfg(target_arch = "wasm32")]
        false
    }
}

/// `work`'s answer, or `None` once `ms` passed first.
async fn within<T>(work: impl Future<Output = T>, ms: u64) -> Option<T> {
    let (mut work, mut limit) = (pin!(work), pin!(sleep_ms(ms)));
    std::future::poll_fn(|cx| match work.as_mut().poll(cx) {
        Poll::Ready(value) => Poll::Ready(Some(value)),
        Poll::Pending => limit.as_mut().poll(cx).map(|()| None),
    })
    .await
}
