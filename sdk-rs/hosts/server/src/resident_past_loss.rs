//! TEAL-1080: tells the trader, with the app closed too, that a side's stop cannot keep its max loss: no
//! stop fits, the one that would sits past liquidation, or the venue took a move and the stop still
//! rests where it was. Each goes out once (`risk.autoStop.failed`), and one `risk.autoStop.resumed`
//! once the side's stop is right again.
use std::collections::{BTreeMap, BTreeSet};

use safe_cex_enforced_risk::host::messages::{Param, RuntimeMessage};
use tealstreet_events::v1::{
    AUTO_STOP_NO_FIT, AUTO_STOP_NOT_MOVED, AUTO_STOP_PAST_LIQUIDATION, AUTO_STOP_WITHIN_MAX_LOSS,
    AccountBody, AccountKind, RiskAutoStopFailedT0, RiskAutoStopFailedT1, RiskAutoStopResumedT0,
    T1, event_id,
};

use super::{
    AutoStopState, MOVE_DEADLINE_MS, PositionSide, Resident, Writer, engine, executor, guarded,
    limits_loss, order_of, position_side, positive, proven_flat, side_key, side_name, side_of,
    store_positions_current, ticker_last,
};

/// How long a case stands before it is told: an add's stop takes seconds to follow.
const TOLD_AFTER_MS: f64 = MOVE_DEADLINE_MS;
/// The same where no stop rests at all.
const TOLD_WITHOUT_STOP_AFTER_MS: f64 = 5_000.0;
/// A side must be without a warning this long before its stop counts as right: longer than the
/// maintainer takes to say that a stop did not move.
pub(super) const RIGHT_AFTER_MS: f64 = MOVE_DEADLINE_MS + 5_000.0;
/// The `rechecks` key of the next look.
const PAST_LOSS_RECHECK: &str = "\u{3}";

/// Which of the three the maintainer's `message` says, with the price the stop should be at.
fn case_of(message: &RuntimeMessage) -> Option<(&'static str, Option<f64>)> {
    let message = match message.params.get("message") {
        Some(Param::Message(inner)) => inner,
        _ => message,
    };
    match message.key {
        "trade.enforced-risk-runtime-auto-no-stop"
        | "trade.enforced-risk-runtime-auto-no-stop-none" => Some((AUTO_STOP_NO_FIT, None)),
        "trade.enforced-risk-runtime-auto-past-liquidation"
        | "trade.enforced-risk-runtime-auto-past-liquidation-none" => {
            Some((AUTO_STOP_PAST_LIQUIDATION, None))
        }
        "trade.enforced-risk-runtime-auto-stop-past" => {
            let price = match message.params.get("price") {
                Some(Param::Number(price)) => positive(*price),
                _ => None,
            };
            Some((AUTO_STOP_NOT_MOVED, price))
        }
        _ => None,
    }
}

fn stop_side(side: PositionSide) -> engine::OrderSide {
    match side {
        PositionSide::Long => engine::OrderSide::Sell,
        PositionSide::Short => engine::OrderSide::Buy,
    }
}

struct Standing {
    reason: &'static str,
    price: Option<f64>,
    since: f64,
}

/// By `side_key`, all of it this resident's own.
#[derive(Default)]
pub(super) struct PastLoss {
    sides: BTreeMap<String, (String, engine::OrderSide)>,
    standing: BTreeMap<String, Standing>,
    /// Since when each side has been without a warning.
    right: BTreeMap<String, f64>,
    /// The sides open when this resident first looked and not yet seen right or flat: what is wrong
    /// there may have been told by another server.
    inherited: Option<BTreeSet<String>>,
}

impl PastLoss {
    pub(super) fn warned(&mut self, m: &str, message: &RuntimeMessage, now: f64) {
        let (symbol, side) = side_of(m);
        let stop = stop_side(side);
        let key = side_key(symbol, stop);
        self.right.remove(&key);
        let Some((reason, price)) = case_of(message) else {
            // another warning took its place: neither still said nor over
            self.standing.remove(&key);
            return;
        };
        let since = match self.standing.get(&key) {
            Some(standing) if standing.reason == reason => standing.since,
            _ => now,
        };
        self.sides.insert(key.clone(), (symbol.to_owned(), stop));
        self.standing.insert(
            key,
            Standing {
                reason,
                price,
                since,
            },
        );
    }

    pub(super) fn cleared(&mut self, m: &str) {
        let (symbol, side) = side_of(m);
        self.standing.remove(&side_key(symbol, stop_side(side)));
    }

    fn forget_inherited(&mut self, key: &str) {
        if let Some(inherited) = &mut self.inherited {
            inherited.remove(key);
        }
    }
}

/// What a round found of one side.
enum Found {
    /// Nothing can be said of it now.
    Unknown,
    /// No position, or Auto SL leaves it alone: what was told ends without a word.
    Over,
    Wrong {
        protected: bool,
    },
    Right,
}

impl Resident {
    /// Runs after a round's passes, so a side without a warning was looked at on this very store.
    pub(super) fn tell_past_loss(&mut self, state: &AutoStopState) {
        if self.writer_now() != Writer::Resident
            || self.page_places().is_some()
            || self.waiting_for_orders.is_some()
        {
            return;
        }
        let now = executor::now_ms();
        self.note_inherited();
        let keys: BTreeSet<String> = self
            .past_loss
            .standing
            .keys()
            .chain(self.past_loss.inherited.iter().flatten())
            .cloned()
            .chain(self.held().past_loss_sides().cloned())
            .collect();
        let mut next = f64::INFINITY;
        for key in keys {
            let Some((symbol, stop)) = self.side_named(&key) else {
                continue;
            };
            let found = self.look_at(state, &key, &symbol, stop);
            if !matches!(found, Found::Right) {
                self.past_loss.right.remove(&key);
            }
            match found {
                Found::Unknown => {}
                Found::Over => {
                    self.past_loss.standing.remove(&key);
                    self.past_loss.forget_inherited(&key);
                    self.held().end_past_loss(&key);
                }
                Found::Wrong { protected } => {
                    let Some(standing) = self.past_loss.standing.get(&key) else {
                        continue;
                    };
                    let wait = match (standing.reason, protected) {
                        // the maintainer waited before it said so
                        (AUTO_STOP_NOT_MOVED, _) => 0.0,
                        (_, true) => TOLD_AFTER_MS,
                        (_, false) => TOLD_WITHOUT_STOP_AFTER_MS,
                    };
                    let due = standing.since + wait;
                    if due > now {
                        next = next.min(due);
                        continue;
                    }
                    let (reason, price) = (standing.reason, standing.price);
                    self.tell_past_loss_of(&key, symbol, stop, reason, price);
                }
                Found::Right => {
                    let since = *self.past_loss.right.entry(key.clone()).or_insert(now);
                    if now - since < RIGHT_AFTER_MS {
                        next = next.min(since + RIGHT_AFTER_MS);
                        continue;
                    }
                    self.past_loss.right.remove(&key);
                    self.past_loss.forget_inherited(&key);
                    if self.held().end_past_loss(&key) {
                        self.tell_within_max_loss(symbol, stop);
                    }
                }
            }
        }
        if next.is_finite() {
            self.rechecks.insert(PAST_LOSS_RECHECK.to_owned(), next);
        }
    }

    /// Once, on the first positions list this resident acts on.
    fn note_inherited(&mut self) {
        if self.past_loss.inherited.is_some() {
            return;
        }
        let open: Vec<(String, engine::OrderSide)> = {
            let store = self.port.store();
            if !store_positions_current(&store) {
                return;
            }
            let held = store.positions.iter().filter(|p| p.contracts != 0.0);
            held.map(|p| {
                let stop = match p.side {
                    engine::PositionSide::Long => engine::OrderSide::Sell,
                    engine::PositionSide::Short => engine::OrderSide::Buy,
                };
                (p.symbol.clone(), stop)
            })
            .collect()
        };
        let mut inherited = BTreeSet::new();
        for (symbol, stop) in open {
            let key = side_key(&symbol, stop);
            self.past_loss.sides.insert(key.clone(), (symbol, stop));
            inherited.insert(key);
        }
        self.past_loss.inherited = Some(inherited);
    }

    /// The side a key names: one of this resident's, or one a predecessor on this box told of.
    fn side_named(&self, key: &str) -> Option<(String, engine::OrderSide)> {
        if let Some(side) = self.past_loss.sides.get(key) {
            return Some(side.clone());
        }
        let (symbol, _) = key.split_once('\0')?;
        [engine::OrderSide::Sell, engine::OrderSide::Buy]
            .into_iter()
            .find(|stop| side_key(symbol, *stop) == key)
            .map(|stop| (symbol.to_owned(), stop))
    }

    fn look_at(
        &self,
        state: &AutoStopState,
        key: &str,
        symbol: &str,
        stop: engine::OrderSide,
    ) -> Found {
        let side = guarded(stop);
        let store = self.port.store();
        if proven_flat(&store, symbol, side, self.coverage)
            || state.is_auto_stop_excluded(&self.account, symbol, side)
        {
            return Found::Over;
        }
        if !self.coverage.covers_symbol(&store, symbol)
            || self.waiting_symbols.contains_key(symbol)
            || !store_positions_current(&store)
        {
            return Found::Unknown;
        }
        let last = ticker_last(&store, symbol);
        let protected = store
            .orders
            .iter()
            .any(|order| limits_loss(&order_of(order), symbol, side, last));
        if self.past_loss.standing.contains_key(key) {
            return Found::Wrong { protected };
        }
        let warned = self.warnings.keys().any(|m| side_of(m) == (symbol, side));
        if warned || !protected {
            return Found::Unknown;
        }
        Found::Right
    }

    fn tell_past_loss_of(
        &mut self,
        key: &str,
        symbol: String,
        stop: engine::OrderSide,
        reason: &'static str,
        price: Option<f64>,
    ) {
        let side = position_side(stop);
        let long = guarded(stop) == PositionSide::Long;
        if !self.held().tell_past_loss(key, reason) {
            return;
        }
        // the trader already heard that this stop may not have been moved, and still hears when it is right
        if reason == AUTO_STOP_NOT_MOVED && self.failed.contains_key(&(symbol.clone(), long)) {
            return;
        }
        let still_open = self
            .past_loss
            .inherited
            .as_ref()
            .is_some_and(|sides| sides.contains(key));
        let position = self.position_mark(&symbol, stop);
        crate::state::Log::warn(&format!(
            "{}: resident auto stop: {symbol} {} told: {reason}",
            self.account,
            side_name(guarded(stop))
        ));
        (self.risk)(AccountBody::RiskAutoStopFailed {
            t0: RiskAutoStopFailedT0 {
                symbol,
                side,
                reason: reason.to_owned(),
                still_open,
                position,
            },
            t1: T1::Present(RiskAutoStopFailedT1 { stop_price: price }),
        });
    }

    /// The same on every server for as long as the position keeps its size and entry price.
    fn position_mark(&self, symbol: &str, stop: engine::OrderSide) -> Option<String> {
        let store = self.port.store();
        let row = store.positions.iter().find(|position| {
            position.symbol == symbol
                && position.contracts != 0.0
                && (position.side == engine::PositionSide::Long)
                    == (stop == engine::OrderSide::Sell)
        })?;
        let position = format!(
            "{}:{}",
            side_key(symbol, stop),
            [row.entry_price, row.contracts]
                .map(|n| n.to_string())
                .join(":")
        );
        let mark = event_id(
            &self.owner,
            &self.account,
            AccountKind::RiskAutoStopFailed,
            &position,
        );
        Some(mark[..16].to_owned())
    }

    fn tell_within_max_loss(&self, symbol: String, stop: engine::OrderSide) {
        crate::state::Log::info(&format!(
            "{}: resident auto stop: {symbol} {} stop is within its max loss again",
            self.account,
            side_name(guarded(stop))
        ));
        (self.risk)(AccountBody::RiskAutoStopResumed {
            t0: RiskAutoStopResumedT0 {
                symbol,
                side: position_side(stop),
                reason: Some(AUTO_STOP_WITHIN_MAX_LOSS.to_owned()),
            },
        });
    }
}
