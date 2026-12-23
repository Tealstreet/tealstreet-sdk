//! TS: autoStopClosedTrade.ts (TEAL-1071). Ends an open trade's frozen max loss when its position closes, on
//! accounts whose position list is never proven complete too. The rule is in the crate's README, "A closed
//! trade's max loss".

use std::rc::Rc;

use super::maintainer::StoreView;
use super::state::{AutoStopState, HostPosition, side_name};
use crate::attached_legs::is_working_opening_row;
use crate::currency::native_position_size;
use crate::types::{Market, Order, OrderSide, PositionSide};

/// TS: ABSENT_IS_CLOSED_MS. No row for this long on a loaded list while asking, with nothing from the exchange
/// saying otherwise: the trade is over.
pub const ABSENT_IS_CLOSED_MS: f64 = 60_000.0;
/// TS: PROVEN_FLAT_MS. The same on a list proven complete, which a fresh record can still be ahead of.
const PROVEN_FLAT_MS: f64 = 2_000.0;
/// TS: ASK_AGAIN_MS.
const ASK_AGAIN_MS: f64 = 15_000.0;
/// TS: FILL_SETTLE_MS. How long the orders list may trail the position row that a fill just made.
const FILL_SETTLE_MS: f64 = 10_000.0;

/// TS: Watch, by account, symbol and side.
#[derive(Clone, Debug)]
pub(super) struct Watch {
    /// The frozen record it follows, as text: another record is another trade.
    record: String,
    /// The trade's row was in this engine's list.
    seen: bool,
    absent_since: Option<f64>,
    /// When a row showed on a side this host had only known as absent.
    shown_at: Option<f64>,
    /// The last answer about the side that was not flat.
    answer: Option<SidePosition>,
    asking_since: Option<f64>,
    asked_at: Option<f64>,
    /// The newest ask, and whether the host still has to send it.
    ask: u64,
    unsent: bool,
    /// Opening size sent from here while absent, and the most that rested besides it.
    sent: f64,
    rested: f64,
    /// When this must be followed again, though no row changes.
    due: Option<f64>,
}

pub(super) type WatchKey = (String, String, &'static str);

/// The store's lists, as [`AutoStopState::follow_closed_trades`] reads them.
pub struct TradesView<'a> {
    pub orders: &'a [Rc<Order>],
    pub positions: &'a [HostPosition],
    pub positions_loaded: bool,
    pub positions_complete: bool,
    pub orders_loaded: bool,
    /// None: a market gone from the list says nothing of its positions.
    pub market_of: &'a dyn Fn(&str) -> Option<Market>,
    pub remaining_native: &'a dyn Fn(&Order) -> Option<f64>,
}

/// One side whose position the exchange itself must be asked for.
#[derive(Clone, Debug, PartialEq)]
pub struct SideAsk {
    pub symbol: String,
    pub side: PositionSide,
    ask: u64,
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

/// TS: restingSize.
fn resting_size(view: &TradesView<'_>, symbol: &str, side: PositionSide) -> f64 {
    let entry = match side {
        PositionSide::Long => OrderSide::Buy,
        PositionSide::Short => OrderSide::Sell,
    };
    view.orders
        .iter()
        .filter(|o| o.symbol == symbol && is_working_opening_row(o, entry, view.orders, None))
        .map(|o| (view.remaining_native)(o).unwrap_or(o.remaining))
        .sum()
}

impl Watch {
    fn new(record: String) -> Self {
        Watch {
            record,
            seen: false,
            absent_since: None,
            shown_at: None,
            answer: None,
            asking_since: None,
            asked_at: None,
            ask: 0,
            unsent: false,
            sent: 0.0,
            rested: 0.0,
            due: None,
        }
    }

    /// TS: follow. True once the trade is over.
    fn follow(
        &mut self,
        view: &TradesView<'_>,
        market: &Market,
        symbol: &str,
        side: PositionSide,
        may_ask: bool,
        now: f64,
    ) -> bool {
        self.due = None;
        let rows = || {
            view.positions
                .iter()
                .map(|row| &row.position)
                .filter(|p| p.symbol == symbol && p.side == side)
        };
        if let Some(open) = rows().find(|p| p.contracts.is_finite() && p.contracts != 0.0) {
            if self.absent_since.is_some() && self.answer != Some(SidePosition::Open) {
                let shown_at = *self.shown_at.get_or_insert(now);
                // a position no larger than the entries filled since is theirs, not the old trade's row arriving late
                let filled = self.sent + self.rested - resting_size(view, symbol, side);
                let size = native_position_size(open, market).unwrap_or(open.contracts.abs());
                if filled > 0.0 && size <= filled * (1.0 + 1e-9) {
                    return true;
                }
                if now - shown_at < FILL_SETTLE_MS {
                    self.due = Some(shown_at + FILL_SETTLE_MS);
                    return false;
                }
            }
            *self = Watch {
                seen: true,
                ..Watch::new(std::mem::take(&mut self.record))
            };
            return false;
        }
        // a row that cannot be read is not a missing one
        if rows().any(|p| p.contracts != 0.0 || p.notional != Some(0.0)) {
            return false;
        }
        if self.seen || self.shown_at.is_some() {
            return true;
        }
        let absent_since = *self.absent_since.get_or_insert(now);
        if view.orders_loaded {
            self.rested = self
                .rested
                .max(resting_size(view, symbol, side) - self.sent);
        }
        if view.positions_complete {
            self.due = Some(absent_since + PROVEN_FLAT_MS);
            return now - absent_since >= PROVEN_FLAT_MS;
        }
        // Rust only: a host that may not ask yet cannot count the time as the exchange's silence
        if !may_ask {
            self.asking_since = None;
            self.unsent = false;
            return false;
        }
        let asking_since = *self.asking_since.get_or_insert(now);
        if self.answer.is_none() && now - asking_since >= ABSENT_IS_CLOSED_MS {
            return true;
        }
        if self.asked_at.is_none_or(|at| now - at >= ASK_AGAIN_MS) {
            self.asked_at = Some(now);
            self.ask += 1;
            self.unsent = true;
        }
        let again = self.asked_at.unwrap_or(now) + ASK_AGAIN_MS;
        self.due = Some(if self.answer.is_none() {
            again.min(asking_since + ABSENT_IS_CLOSED_MS)
        } else {
            again
        });
        false
    }
}

impl AutoStopState {
    /// Whether the account holds an open trade's record: with none there is nothing to follow.
    pub fn has_open_frozen_max_loss(&self, account: &str) -> bool {
        !self.open_frozen_max_losses(account).is_empty()
    }

    /// TS: followClosedTrades, on every frame and before every plan; true when one was dropped. `only` one
    /// symbol where the caller has read no other market. `may_ask`: the host may ask the exchange now
    /// ([`Self::take_side_asks`]); while it may not, time without a row proves nothing either.
    pub fn follow_closed_trades(
        &mut self,
        account: &str,
        only: Option<&str>,
        view: &TradesView<'_>,
        may_ask: bool,
        now: f64,
    ) -> bool {
        let mut open = self.open_frozen_max_losses(account);
        open.retain(|(symbol, ..)| only.is_none_or(|only| only == symbol));
        self.closed_trades.retain(|(owner, symbol, side), _| {
            owner != account
                || only.is_some_and(|only| only != symbol)
                || open
                    .iter()
                    .any(|(held, held_side, _)| held == symbol && side_name(*held_side) == *side)
        });
        let mut dropped = false;
        for (symbol, side, record) in open {
            let key = key_of(account, &symbol, side);
            let held = self.closed_trades.remove(&key);
            // an unread list or a market gone from it says nothing: what was seen before it is no longer evidence
            let market = view
                .positions_loaded
                .then(|| (view.market_of)(&symbol))
                .flatten();
            let Some(market) = market else { continue };
            let mut watch = held
                .filter(|watch| watch.record == record)
                .unwrap_or_else(|| Watch::new(record));
            if watch.follow(view, &market, &symbol, side, may_ask, now) {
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
            orders: view.orders,
            positions: view.positions,
            positions_loaded: view.positions_loaded,
            positions_complete: view.positions_complete,
            orders_loaded: view.orders_loaded,
            market_of: &|_| view.market.cloned(),
            remaining_native: view.remaining_native,
        };
        // only the host that writes the account's stops runs a pass
        self.follow_closed_trades(account, Some(symbol), &trades, true, now);
    }

    /// The sides to ask the exchange about, each once; [`Self::note_side_answer`] takes each answer.
    pub fn take_side_asks(&mut self, account: &str) -> Vec<SideAsk> {
        self.closed_trades
            .iter_mut()
            .filter(|((owner, ..), _)| owner == account)
            .filter_map(|held| std::mem::take(&mut held.1.unsent).then_some(held))
            .map(|((_, symbol, side), watch)| SideAsk {
                symbol: symbol.clone(),
                side: match *side {
                    "short" => PositionSide::Short,
                    _ => PositionSide::Long,
                },
                ask: watch.ask,
            })
            .collect()
    }

    /// What the exchange answered an ask; true when it ended the trade. No call at all where the read failed or
    /// the venue has none: the time without a row decides.
    pub fn note_side_answer(&mut self, account: &str, ask: &SideAsk, answer: SidePosition) -> bool {
        let key = key_of(account, &ask.symbol, ask.side);
        let Some(watch) = self.closed_trades.get_mut(&key) else {
            return false;
        };
        if watch.seen || watch.ask != ask.ask {
            return false;
        }
        // flat at the exchange after the record was made: whatever shows there now is another trade
        if answer == SidePosition::Flat {
            self.closed_trades.remove(&key);
            self.forget_open_frozen_max_loss(account, &ask.symbol, ask.side);
            return true;
        }
        // an entry of the next trade may be what is open there
        if answer == SidePosition::Unlisted || watch.sent + watch.rested == 0.0 {
            watch.answer = Some(answer);
        }
        false
    }

    /// When the account's trades must be followed again though no row changes; None while none waits.
    pub fn closed_trades_due(&self, account: &str) -> Option<f64> {
        self.closed_trades
            .iter()
            .filter(|((owner, ..), _)| owner == account)
            .filter_map(|(_, watch)| watch.due)
            .min_by(f64::total_cmp)
    }

    /// TS: noteOpeningWhileAbsent. An opening order is about to be sent: on a side with no row, a position it
    /// fills is a new trade's.
    pub fn note_opening_while_absent(
        &mut self,
        account: &str,
        symbol: &str,
        side: PositionSide,
        native_size: f64,
    ) {
        if let Some(watch) = self.closed_trades.get_mut(&key_of(account, symbol, side))
            && watch.absent_since.is_some()
            && watch.shown_at.is_none()
        {
            watch.sent += native_size;
        }
    }

    /// TS: closedTradeUnsettled. The side shows no position on a list not proven complete, and its open trade's
    /// record is not known to be over: price no resting entry's stop there, since neither that record nor the
    /// live balance is known to be right for it.
    pub fn closed_trade_unsettled(
        &self,
        account: &str,
        symbol: &str,
        side: PositionSide,
        positions_complete: bool,
    ) -> bool {
        !positions_complete
            && self
                .closed_trades
                .get(&key_of(account, symbol, side))
                .is_some_and(|watch| watch.absent_since.is_some() && watch.shown_at.is_none())
    }
}
