//! A simulated exchange behind the account port. It behaves as Hyperliquid was seen to in
//! the live runs: a level's own stop is listed with it, does nothing until it has filled
//! completely and goes with a cancelled remainder, and every reduce-only order goes when the
//! position does. Nothing here reaches a network.

#![allow(dead_code)] // each test file uses its own part of it

use std::cell::{Cell, Ref, RefCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::rc::Rc;
use std::time::Duration;

use safe_cex_algo_grid::factory::{GridFactory, GridHost, plan_json};
use safe_cex_algo_grid::*;
use safe_cex_algos::{
    AccountPort, AlgoCx, AlgoFactory, AlgoStore, Change, CommandFuture, Scope, Sent, executor,
};
use safe_cex_engine::engine::{Command, CommandId, Fill, Query, VenueAction};
use safe_cex_engine::error::{
    ErrorCause, ErrorKind, Outcome, VenueError, already_filled, closed_unconfirmed,
};
use safe_cex_engine::model::*;
use safe_cex_engine::write_plan::{
    AppliedEffect, Element, ElementOutcome, ElementOutcomes, ElementResult, LegRole,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::LocalSet;

pub const SYMBOL: &str = "BTC";
const HALF: f64 = 0.0005;

/// What an order is to the grid, told from what it sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Level,
    Close,
    Stop,
    Market,
}

pub fn kind(order: &PlaceOrderOpts) -> Kind {
    match (order.kind, order.reduce_only) {
        (OrderType::Limit, Some(true)) => Kind::Close,
        (OrderType::Limit, _) => Kind::Level,
        (OrderType::StopLoss, _) => Kind::Stop,
        _ => Kind::Market,
    }
}

#[derive(Clone, Debug)]
pub enum Fault {
    /// Proven not placed.
    Refuse(Outcome, Option<ErrorKind>, Option<ErrorCause>),
    /// The answer is lost, whether or not the order landed.
    Lose { landed: bool },
    /// The answer is lost, the level rests, and nothing says it has no stop.
    LoseBare,
    /// The level rests and its stop is refused.
    RefuseStop,
    /// The level rests and nothing says it has no stop.
    MissStop,
    /// The order lands and the port never answers.
    Hang,
    /// It never lands and the port never answers.
    Vanish,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CancelFault {
    Hang,
    /// The answer is lost and the order stays.
    Lose,
    /// It never leaves.
    Refuse,
    /// It goes, and the exchange only says that it is no longer open.
    Unread,
}

#[derive(Clone, Debug)]
pub struct Row {
    pub client_id: String,
    pub kind: Kind,
    pub price: f64,
    pub amount: f64,
    pub filled: f64,
    pub open: bool,
    /// Its level still rests, so it cannot fire yet.
    pub waiting: bool,
    pub parent: Option<u64>,
    /// A stop for the whole position, whatever its size.
    pub whole: bool,
    /// It has fired, and its close has neither filled nor been refused yet.
    pub triggered: bool,
    /// That close was refused. No look-up by client ID finds such an order.
    pub refused: bool,
    side: OrderSide,
}

#[derive(Default)]
pub struct Sim {
    store: RefCell<AlgoStore>,
    ids: Cell<CommandId>,
    subscribers: RefCell<Vec<mpsc::UnboundedSender<Change>>>,
    pub rows: RefCell<BTreeMap<u64, Row>>,
    /// Signed: a long is positive.
    pub position: Cell<f64>,
    pub sent: RefCell<Vec<PlaceOrderOpts>>,
    /// Every write in order: a kind for a placement, `cancel <kind>` for a cancel.
    pub writes: RefCell<Vec<(f64, String)>>,
    pub emits: RefCell<Vec<(String, Value)>>,
    pub faults: RefCell<Vec<(Kind, VecDeque<Fault>)>>,
    pub cancel_faults: RefCell<Vec<(Kind, VecDeque<CancelFault>)>>,
    /// How many orders each cancel command named.
    pub cancels: RefCell<Vec<usize>>,
    /// Every order a cancel named, in that order.
    pub cancelled: RefCell<Vec<u64>>,
    /// How long a cancel waits behind other writes before it leaves.
    pub cancels_wait: Cell<u64>,
    /// No look-up finds the order, or with `lookups_break` none is answered.
    pub lookups_fail: Cell<bool>,
    pub lookups_break: Cell<bool>,
    /// The one order that no look-up finds.
    pub unfound: Cell<Option<u64>>,
    /// No look-up finds a stop from this ID on.
    pub unfound_from: Cell<Option<u64>>,
    /// The one order that no list of the open orders has.
    pub hidden: Cell<Option<u64>>,
    /// One more that neither a list nor a look-up has.
    pub hidden_too: Cell<Option<u64>>,
    /// The lists of the open orders lag: they don't have a stop from this ID on.
    pub unlisted_from: Cell<Option<u64>>,
    /// When each list was asked for that `lists_fail` kept back.
    pub lists_asked: RefCell<Vec<f64>>,
    /// No list of the open orders ever comes.
    pub lists_fail: Cell<bool>,
    pub lists: Cell<u32>,
    /// Only a stop for the whole position is never found.
    pub whole_stops_hidden: Cell<bool>,
    /// The open orders never list a level's stop.
    pub stops_unlisted: Cell<bool>,
    /// Nothing ever finds a level's stop.
    pub own_stops_hidden: Cell<bool>,
    pub lookups: Cell<u32>,
    pub fill_reads: Cell<u32>,
    /// Look-ups without an answer yet, and the most there ever were.
    pub looking: Rc<Cell<(u32, u32)>>,
    pub fills_fail: Cell<bool>,
    /// The list of fills does not have the newest ones yet.
    pub fills_late: Cell<bool>,
    /// How much longer the answer to a stop's look-up takes. It says what was true when asked.
    pub stop_lookups_take: Cell<u64>,
    /// How many such answers were asked for while they were slow.
    pub slow_stop_lookups: Cell<u32>,
    /// How much longer the answer to each next stop takes.
    pub stops_take: RefCell<VecDeque<u64>>,
    /// No read of the positions succeeds.
    pub positions_fail: Cell<bool>,
    /// How much longer the answer to a market close takes.
    pub closes_take: Cell<u64>,
    /// The most the grid ever held or could have come to hold.
    pub peak: Cell<f64>,
    /// The venue leaves resting stops alone when the position goes flat.
    pub stops_stay: Cell<bool>,
    /// The venue reports its fills without a price.
    pub unpriced: Cell<bool>,
    /// Fills land without an event, as while the feed is down.
    pub silent: Cell<bool>,
    /// Checks that the last copy a client was sent names every order as it arrives.
    pub saved_first: Cell<bool>,
    /// The next cancelled order fills just before its cancel arrives, with no news of it.
    pub fills_before_cancel: Cell<bool>,
    /// How far the exchange's clock is ahead of ours. `None`: it never says what time it is.
    pub clock_ahead: Cell<Option<f64>>,
    /// Every cancel that named a client ID instead of an order ID.
    pub cancelled_by_client_id: RefCell<Vec<String>>,
}

fn error(outcome: Outcome, kind: Option<ErrorKind>, cause: Option<ErrorCause>) -> VenueError {
    VenueError {
        message: "simulated".into(),
        outcome: Some(outcome),
        kind,
        cause_code: cause,
        ..Default::default()
    }
}

fn unknown() -> VenueError {
    error(Outcome::Unknown, Some(ErrorKind::Timeout), None)
}

/// The client ID of the stop sent with the level `id`.
fn stop_client_id(id: u64) -> String {
    format!("0x74736764{:024x}", 0xf000 + id)
}

impl Sim {
    fn next(&self) -> u64 {
        self.rows.borrow().keys().last().map_or(1, |last| last + 1)
    }

    fn take<T>(list: &RefCell<Vec<(Kind, VecDeque<T>)>>, kind: Kind) -> Option<T> {
        let mut list = list.borrow_mut();
        list.iter_mut()
            .find(|(of, queue)| *of == kind && !queue.is_empty())
            .and_then(|(_, queue)| queue.pop_front())
    }

    pub fn fail(&self, kind: Kind, faults: impl IntoIterator<Item = Fault>) {
        self.faults
            .borrow_mut()
            .push((kind, faults.into_iter().collect()));
    }

    pub fn fail_cancel(&self, kind: Kind, faults: impl IntoIterator<Item = CancelFault>) {
        self.cancel_faults
            .borrow_mut()
            .push((kind, faults.into_iter().collect()));
    }

    fn add(&self, order: &PlaceOrderOpts, with_stop: bool) -> u64 {
        let id = self.next();
        let held = self.position.get().abs();
        // As the Hyperliquid adapter decides it.
        let whole = kind(order) == Kind::Stop
            && (order.amount == 0.0
                || (order.attached_stop_scope != Some(AttachedStopScope::Order)
                    && order.amount >= held - HALF));
        let row = Row {
            client_id: order.client_order_id.clone().unwrap(),
            kind: kind(order),
            price: order.price.unwrap_or(0.0),
            amount: if whole { held } else { order.amount },
            filled: 0.0,
            open: true,
            waiting: false,
            parent: None,
            whole,
            triggered: false,
            refused: false,
            side: order.side,
        };
        self.rows.borrow_mut().insert(id, row);
        if let (Some(price), true) = (order.stop_loss, with_stop) {
            let stop = Row {
                client_id: stop_client_id(id),
                kind: Kind::Stop,
                price,
                amount: order.amount,
                filled: 0.0,
                open: true,
                waiting: true,
                parent: Some(id),
                whole: false,
                triggered: false,
                refused: false,
                side: match order.side {
                    OrderSide::Buy => OrderSide::Sell,
                    OrderSide::Sell => OrderSide::Buy,
                },
            };
            self.rows.borrow_mut().insert(id + 1, stop);
        }
        id
    }

    /// `None` never answers.
    fn place(&self, order: &PlaceOrderOpts) -> Option<Result<String, VenueError>> {
        if self.saved_first.get() {
            let emits = self.emits.borrow();
            let last = emits.iter().rfind(|(op, _)| op == "grid:stateUpdate");
            let packed = &last.unwrap().1["grids"][0]["saved"];
            let copy = unpack::<Value>(packed, &mut UNPACKED_MAX.clone());
            let id = order.client_order_id.as_deref().unwrap();
            assert!(copy.unwrap().unwrap().to_string().contains(id), "{id}");
        }
        self.sent.borrow_mut().push(order.clone());
        let kind = kind(order);
        self.wrote(format!("{kind:?}"));
        let (mut with_stop, mut answer) = (true, None);
        match Self::take(&self.faults, kind) {
            Some(Fault::Refuse(outcome, kind, cause)) => {
                return Some(Err(error(outcome, kind, cause)));
            }
            Some(Fault::Lose { landed: false }) => return Some(Err(unknown())),
            Some(Fault::Lose { landed: true }) => answer = Some(unknown()),
            Some(Fault::LoseBare) => (with_stop, answer) = (false, Some(unknown())),
            Some(Fault::RefuseStop) => (with_stop, answer) = (false, Some(VenueError::default())),
            Some(Fault::MissStop) => with_stop = false,
            Some(Fault::Vanish) => return None,
            Some(Fault::Hang) => {
                self.add(order, true);
                self.note_peak();
                return None;
            }
            None => {}
        }
        let id = self.add(order, with_stop);
        let whole = self.rows.borrow()[&id].whole;
        if kind == Kind::Market {
            self.execute(id, order.amount);
        }
        self.note_peak();
        Some(match answer {
            // As on Hyperliquid, which gives a stop for the whole position no ID.
            None if whole => Ok(json!([order.client_order_id]).to_string()),
            None => Ok(json!([id.to_string()]).to_string()),
            Some(lost) if lost.outcome.is_some() => Err(lost),
            Some(_) => {
                let row = |index, role, result| ElementOutcome {
                    element: Element {
                        index,
                        client_order_id: None,
                        role: Some(role),
                    },
                    result,
                };
                Err(VenueError {
                    elements: Some(Box::new(ElementOutcomes(vec![
                        row(
                            0,
                            LegRole::Entry,
                            ElementResult::Placed {
                                order_ids: vec![id.to_string()],
                            },
                        ),
                        row(
                            1,
                            LegRole::StopLoss,
                            ElementResult::NotSent {
                                error: Some(Box::new(error(Outcome::Rejected, None, None))),
                            },
                        ),
                    ]))),
                    ..error(Outcome::Rejected, None, None)
                })
            }
        })
    }

    fn wrote(&self, what: String) {
        self.writes.borrow_mut().push((executor::now_ms(), what));
    }

    /// One command, answered as the engine does: with each order's own result if one failed.
    fn cancel_all(&self, ids: impl Iterator<Item = u64>) -> Option<Result<String, VenueError>> {
        let answers: Vec<_> = ids.map(|id| self.cancel(id)).collect();
        let mut answers: Vec<_> = answers.into_iter().collect::<Option<_>>()?;
        if answers.len() == 1 {
            return answers.pop();
        }
        let Some(first) = answers.iter().find_map(|answer| answer.as_ref().err()) else {
            return answers.pop();
        };
        let mut failed = first.clone();
        failed.cause_code = None;
        let rows = answers
            .into_iter()
            .enumerate()
            .map(|(index, answer)| ElementOutcome {
                element: Element {
                    index,
                    client_order_id: None,
                    role: None,
                },
                result: match answer {
                    Ok(_) => ElementResult::Applied {
                        effect: AppliedEffect::Cancel,
                        target_order_id: None,
                        position_key: None,
                    },
                    Err(error) if error.outcome == Some(Outcome::Unknown) => {
                        ElementResult::Unknown {
                            error: Box::new(error),
                        }
                    }
                    Err(error) => ElementResult::NotSent {
                        error: Some(Box::new(error)),
                    },
                },
            });
        failed.elements = Some(Box::new(ElementOutcomes(rows.collect())));
        Some(Err(failed))
    }

    /// Nothing says which order it was, or whether there ever was one.
    fn cancel_by_client_id(&self, client_id: &str) -> Option<Result<String, VenueError>> {
        let named = client_id.to_owned();
        self.cancelled_by_client_id.borrow_mut().push(named);
        let rows = self.rows.borrow();
        let mut open = rows.iter().filter(|(_, row)| row.open);
        let found = open.find(|(_, row)| row.client_id == client_id);
        let id = found.map(|(id, _)| *id);
        drop(rows);
        match id {
            Some(id) => self.cancel(id),
            None => Some(Err(closed_unconfirmed(SYMBOL, "gone", false))),
        }
    }

    /// `None` never answers.
    fn cancel(&self, id: u64) -> Option<Result<String, VenueError>> {
        let of = self.rows.borrow()[&id].kind;
        self.wrote(format!("cancel {of:?}"));
        self.cancelled.borrow_mut().push(id);
        match Self::take(&self.cancel_faults, of) {
            Some(CancelFault::Hang) => return None,
            Some(CancelFault::Lose) => return Some(Err(unknown())),
            Some(CancelFault::Refuse) => return Some(Err(error(Outcome::NotSent, None, None))),
            Some(CancelFault::Unread) => {
                self.remove(id);
                return Some(Err(closed_unconfirmed(SYMBOL, "gone", false)));
            }
            None => {}
        }
        let row = self.rows.borrow()[&id].clone();
        if row.triggered {
            return Some(Err(closed_unconfirmed(SYMBOL, "gone", true)));
        }
        if !row.open && row.amount - row.filled < HALF {
            return Some(Err(already_filled(SYMBOL, None)));
        }
        if self.fills_before_cancel.take() {
            self.silent.set(true);
            self.execute(id, f64::MAX);
            self.silent.set(false);
            let gone = Some(ErrorCause::OrderGone);
            return Some(Err(error(Outcome::Rejected, None, gone)));
        }
        self.remove(id);
        self.publish(Change {
            orders: true,
            ..Change::default()
        });
        Some(Ok("null".into()))
    }

    /// The order goes. As on Hyperliquid, a level that has not filled completely takes its
    /// own stop with it.
    pub fn remove(&self, id: u64) {
        let mut rows = self.rows.borrow_mut();
        let row = rows.get_mut(&id).unwrap();
        row.open = false;
        let full = row.amount - row.filled < HALF;
        for stop in rows.values_mut().filter(|row| row.parent == Some(id)) {
            stop.open &= full;
            stop.waiting &= !full;
        }
    }

    /// `amount` of the order trades, as far as it can.
    pub fn execute(&self, id: u64, amount: f64) {
        if let Some(row) = self.rows.borrow_mut().get_mut(&id).filter(|row| row.whole) {
            row.amount = row.filled + self.position.get().abs();
        }
        let row = self.rows.borrow()[&id].clone();
        let mut amount = amount.min(row.amount - row.filled);
        let sign = if row.side == OrderSide::Buy {
            1.0
        } else {
            -1.0
        };
        if row.kind != Kind::Level {
            amount = amount.min((-sign * self.position.get()).max(0.0));
        }
        if !row.open || amount < HALF {
            return;
        }
        let price = match row.kind {
            Kind::Market => self.store.borrow().tickers[SYMBOL].mark,
            _ => row.price,
        };
        self.position.set(self.position.get() + sign * amount);
        {
            let mut rows = self.rows.borrow_mut();
            let own = rows.get_mut(&id).unwrap();
            own.filled += amount;
            own.open = own.amount - own.filled >= HALF && own.kind != Kind::Market;
            // As on Hyperliquid, a part fill leaves the level's own stop inactive.
            if row.kind == Kind::Level && own.amount - own.filled < HALF {
                for stop in rows.values_mut().filter(|row| row.parent == Some(id)) {
                    stop.waiting = false;
                }
            }
            if self.position.get().abs() < HALF {
                self.position.set(0.0);
                for row in rows.values_mut() {
                    row.open &= row.kind == Kind::Level
                        || row.waiting
                        || (row.kind == Kind::Stop && self.stops_stay.get());
                }
            }
        }
        let fill = Fill {
            id: None,
            order_id: id.to_string(),
            symbol: SYMBOL.into(),
            side: row.side,
            price: if self.unpriced.get() { 0.0 } else { price },
            amount,
        };
        self.publish(Change {
            orders: true,
            positions: true,
            fills: vec![fill],
            ..Change::default()
        });
    }

    /// Rewrites the store as the account's frames would, then tells the grid.
    pub fn publish(&self, change: Change) {
        {
            let rows = self.rows.borrow();
            let mut store = self.store.borrow_mut();
            // A level's own stop is listed from placement, though it cannot fire yet.
            store.orders = rows
                .iter()
                .filter(|(_, row)| row.open)
                .filter(|(_, row)| row.parent.is_none() || !self.unlisted())
                .filter(|(id, row)| {
                    let from = self.unlisted_from.get().unwrap_or(u64::MAX);
                    (row.kind != Kind::Stop || **id < from)
                        && self.hidden.get() != Some(**id)
                        && self.hidden_too.get() != Some(**id)
                })
                .map(|(id, row)| order(*id, row))
                .collect();
            store.positions = position(self.position.get()).into_iter().collect();
        }
        if self.silent.get() {
            return;
        }
        for subscriber in self.subscribers.borrow().iter() {
            let _ = subscriber.send(change.clone());
        }
    }

    /// The answer to a list that was asked for then.
    pub fn list_arrives(&self, asked: f64) {
        self.store.borrow_mut().account_orders_read_at = Some(asked);
        self.publish(Change {
            orders: true,
            orders_read: true,
            ..Change::default()
        });
    }

    /// The trader changes the position outside the grid.
    pub fn trader_adds(&self, amount: f64) {
        self.position.set(self.position.get() + amount);
        self.publish(Change {
            positions: true,
            ..Change::default()
        });
    }

    /// A stop that is not the grid's. Returns its ID.
    pub fn others_stop(&self, client_id: &str, price: f64, amount: f64) -> u64 {
        let id = self.next();
        let row = Row {
            client_id: client_id.into(),
            kind: Kind::Stop,
            price,
            amount,
            filled: 0.0,
            open: true,
            waiting: false,
            parent: None,
            whole: false,
            triggered: false,
            refused: false,
            side: OrderSide::Sell,
        };
        self.rows.borrow_mut().insert(id, row);
        self.publish(Change {
            orders: true,
            ..Change::default()
        });
        id
    }

    /// The exchange says what time it is, as each read of the positions does.
    pub fn tells_time(&self) {
        if let Some(ahead) = self.clock_ahead.get() {
            let now = executor::now_ms();
            let mut store = self.store.borrow_mut();
            store.exchange_time.see(now + ahead, now);
        }
    }

    /// The expiry of the `nth` stop that was sent, on the exchange's clock.
    pub fn expiry(&self, nth: usize) -> Option<f64> {
        let sent = self.sent.borrow();
        let mut stops = sent.iter().filter(|order| kind(order) == Kind::Stop);
        let id = stops.nth(nth).unwrap().client_order_id.clone().unwrap();
        safe_cex_engine::client_order_id::expiry(&id).map(|at| at as f64)
    }

    /// The exchange stopped accepting the account's writes, as its answer to one said.
    pub fn out_of_requests(&self) {
        let now = executor::now_ms();
        self.store.borrow_mut().exchange_time.requests_refused_at = Some(now);
    }

    /// The `nth` stop that was sent arrives only now. Its command still has no answer.
    pub fn arrives(&self, nth: usize) -> u64 {
        let stop = {
            let sent = self.sent.borrow();
            let mut stops = sent.iter().filter(|order| kind(order) == Kind::Stop);
            stops.nth(nth).unwrap().clone()
        };
        let id = self.add(&stop, false);
        self.publish(Change {
            orders: true,
            ..Change::default()
        });
        id
    }

    /// The stop fires. What becomes of its close is not known yet.
    pub fn triggers(&self, id: u64) {
        let mut rows = self.rows.borrow_mut();
        let row = rows.get_mut(&id).unwrap();
        (row.open, row.triggered) = (false, true);
        drop(rows);
        self.publish(Change {
            orders: true,
            ..Change::default()
        });
    }

    /// Everything on the coin is cancelled by someone else.
    pub fn someone_cancels_all(&self) {
        for (id, _) in [Kind::Level, Kind::Close, Kind::Stop]
            .map(|of| self.open(of))
            .concat()
        {
            self.remove(id);
            self.rows.borrow_mut().get_mut(&id).unwrap().open = false;
        }
        self.publish(Change {
            orders: true,
            ..Change::default()
        });
    }

    /// `(size, for the whole position)` of every live stop that can fire.
    pub fn live_stops(&self) -> Vec<(f64, bool)> {
        let stops = self.open(Kind::Stop);
        let live = stops.iter().filter(|(_, row)| !row.waiting);
        live.map(|(_, row)| ((row.amount * 1_000.0).round() / 1_000.0, row.whole))
            .collect()
    }

    /// Whether the open orders were read yet.
    pub fn orders_loaded(&self, loaded: bool) {
        self.store.borrow_mut().loaded.as_mut().unwrap().orders = loaded;
    }

    /// The stream had a gap, and the account was not listed again yet.
    pub fn orders_stale(&self, stale: bool) {
        self.store
            .borrow_mut()
            .loaded
            .as_mut()
            .unwrap()
            .orders_stale = stale;
    }

    /// The stream had a gap, and the positions were not listed again yet.
    pub fn positions_stale(&self, stale: bool) {
        let mut store = self.store.borrow_mut();
        store.loaded.as_mut().unwrap().positions_stale = stale;
    }

    pub fn reconnect(&self) {
        self.silent.set(false);
        self.publish(Change {
            orders: true,
            positions: true,
            resync: true,
            ..Change::default()
        });
    }

    fn unlisted(&self) -> bool {
        self.stops_unlisted.get() || self.own_stops_hidden.get()
    }

    fn look_up(&self, client_id: &str) -> Result<String, VenueError> {
        self.lookups.set(self.lookups.get() + 1);
        if self.lookups_break.get() {
            return Err(unknown());
        }
        let rows = self.rows.borrow();
        // An edit makes another order with the same client ID. The one that is open answers.
        let ours = rows.iter().filter(|(_, row)| row.client_id == client_id);
        let found = ours.max_by_key(|(id, row)| (row.open, **id));
        let Some((id, row)) = found.filter(|(id, row)| {
            !self.lookups_fail.get()
                && self.unfound.get() != Some(**id)
                && self.hidden_too.get() != Some(**id)
                && !(row.whole && self.whole_stops_hidden.get())
                && !(row.parent.is_some() && self.own_stops_hidden.get())
                && !row.refused
                && !(row.kind == Kind::Stop
                    && self.unfound_from.get().is_some_and(|from| **id >= from))
        }) else {
            return Ok(r#"{"found":false,"definitive":false}"#.into());
        };
        let status = match row {
            row if row.open || row.triggered => "open",
            row if row.amount - row.filled < HALF => "closed",
            _ => "canceled",
        };
        let attached: Vec<Value> = rows
            .iter()
            .filter(|(_, stop)| stop.parent == Some(*id) && !self.unlisted())
            .map(|(id, stop)| {
                json!({
                    "id": id.to_string(),
                    "clientOrderId": stop.client_id,
                    "price": stop.price,
                    "amount": stop.amount,
                })
            })
            .collect();
        let mut answer = json!({
            "found": true,
            "order": {
                "id": id.to_string(), "status": status, "filled": row.filled,
                "type": if row.kind == Kind::Stop { "stop_market" } else { "limit" },
                "side": row.side, "price": row.price, "amount": row.amount,
            },
        });
        if row.triggered {
            answer["triggered"] = json!(true);
        }
        if !attached.is_empty() {
            answer["attached"] = json!(attached);
        } else if row.kind == Kind::Level {
            // Whether or not the venue took the stop.
            answer["attachedStopClientId"] = json!(stop_client_id(*id));
        }
        Ok(answer.to_string())
    }

    /// The feed tells of a fill of the level at `price`, which has already happened.
    pub fn tell_fill(&self, price: f64, amount: f64) {
        let id = {
            let rows = self.rows.borrow();
            let level = |row: &Row| row.kind == Kind::Level && row.price == price;
            *rows.iter().find(|(_, row)| level(row)).unwrap().0
        };
        self.publish(Change {
            positions: true,
            fills: vec![Fill {
                id: None,
                order_id: id.to_string(),
                symbol: SYMBOL.into(),
                side: self.rows.borrow()[&id].side,
                price,
                amount,
            }],
            ..Change::default()
        });
    }

    fn read_fills(&self, ids: &str) -> Result<String, VenueError> {
        self.fill_reads.set(self.fill_reads.get() + 1);
        if self.lookups_fail.get() || self.fills_fail.get() {
            return Err(unknown());
        }
        let rows = self.rows.borrow();
        let filled = ids.split(',').filter_map(|id| {
            let row = &rows[&id.parse().unwrap()];
            (row.filled > 0.0 && !self.fills_late.get())
                .then(|| json!({"orderId": id, "qty": row.filled}))
        });
        Ok(json!(filled.collect::<Vec<_>>()).to_string())
    }

    fn note_peak(&self) {
        let rows = self.rows.borrow();
        let resting: f64 = rows
            .values()
            .filter(|row| row.open && row.kind == Kind::Level)
            .map(|row| row.amount - row.filled)
            .sum();
        let reach = self.position.get().abs() + resting;
        self.peak.set(self.peak.get().max(reach));
    }

    pub fn quote(&self, mark: f64) {
        let mut store = self.store.borrow_mut();
        store.tickers.insert(SYMBOL.into(), ticker(mark));
        drop(store);
        self.publish(Change {
            tickers: true,
            ..Change::default()
        });
    }

    /// Moves the market there, trading every order it reaches.
    pub fn trade_to(&self, mark: f64) {
        self.quote(mark);
        let reached: Vec<(u64, f64)> = self
            .rows
            .borrow()
            .iter()
            .filter(|(_, row)| row.open && !row.waiting)
            .filter(|(_, row)| {
                // A sell stop fires on the way down, as a resting buy fills.
                let falling = (row.kind == Kind::Stop) == (row.side == OrderSide::Sell);
                if falling {
                    mark <= row.price
                } else {
                    mark >= row.price
                }
            })
            .map(|(id, row)| (*id, row.amount))
            .collect();
        for (id, amount) in reached {
            self.execute(id, amount);
        }
    }

    pub fn open(&self, kind: Kind) -> Vec<(u64, Row)> {
        self.rows
            .borrow()
            .iter()
            .filter(|(_, row)| row.open && row.kind == kind)
            .map(|(id, row)| (*id, row.clone()))
            .collect()
    }

    pub fn level_at(&self, price: f64) -> u64 {
        let levels = self.open(Kind::Level);
        levels.iter().find(|(_, row)| row.price == price).unwrap().0
    }

    /// The first level, once it rests.
    pub async fn next_level(&self) -> u64 {
        loop {
            if let Some((id, _)) = self.open(Kind::Level).first() {
                return *id;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    pub fn wrote_cancel_of(&self, of: Kind) -> bool {
        let wanted = format!("cancel {of:?}");
        self.writes.borrow().iter().any(|(_, what)| *what == wanted)
    }

    pub fn sent(&self, of: Kind) -> usize {
        self.sent.borrow().iter().filter(|o| kind(o) == of).count()
    }

    pub fn told(&self, text: &str) -> bool {
        self.emits
            .borrow()
            .iter()
            .any(|(op, data)| op == "warning" && data["message"].as_str().unwrap().contains(text))
    }
}

/// No book is watched, so bid and ask are zero, as on Hyperliquid.
fn ticker(mark: f64) -> Ticker {
    Ticker {
        id: SYMBOL.into(),
        symbol: SYMBOL.into(),
        bid: 0.0,
        ask: 0.0,
        last: mark,
        mark,
        index: mark,
        mid_price: None,
        percentage: 0.0,
        open_interest: 0.0,
        funding_rate: 0.0,
        funding_time: 0.0,
        volume: 0.0,
        quote_volume: 0.0,
    }
}

fn order(id: u64, row: &Row) -> Order {
    Order {
        id: id.to_string(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: SYMBOL.into(),
        kind: if row.kind == Kind::Stop {
            OrderType::StopLoss
        } else {
            OrderType::Limit
        },
        side: row.side,
        price: row.price,
        amount: row.amount,
        filled: row.filled,
        remaining: row.amount - row.filled,
        reduce_only: row.kind != Kind::Level,
        close: None,
        client_order_id: Some(row.client_id.clone()),
        time_in_force: None,
        last_update: 0.0,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}

fn position(size: f64) -> Option<Position> {
    (size != 0.0).then(|| Position {
        id: SYMBOL.into(),
        symbol: SYMBOL.into(),
        side: if size > 0.0 {
            PositionSide::Long
        } else {
            PositionSide::Short
        },
        entry_price: 0.0,
        notional: 0.0,
        leverage: 1.0,
        margin_type: None,
        position_mode: None,
        unrealized_pnl: 0.0,
        realized_pnl: None,
        contracts: size.abs(),
        liquidation_price: 0.0,
        margin_size: None,
        last_update: None,
    })
}

impl AccountPort for Sim {
    fn store(&self) -> Ref<'_, AlgoStore> {
        self.store.borrow()
    }
    fn subscribe(&self) -> mpsc::UnboundedReceiver<Change> {
        let (sender, receiver) = mpsc::unbounded_channel();
        self.subscribers.borrow_mut().push(sender);
        receiver
    }
    fn next_command_id(&self) -> CommandId {
        self.ids.set(self.ids.get() + 1);
        self.ids.get()
    }
    fn command(&self, command: Command) -> CommandFuture {
        let answer = match &command {
            Command::PlaceOrders { orders, .. } => {
                assert_eq!(orders.len(), 1, "each order is answered on its own");
                self.place(&orders[0])
            }
            Command::CancelOrdersWithSymbols {
                orders,
                own_orders: true,
                ..
            } => {
                assert!(orders.iter().all(|order| order.symbol == SYMBOL));
                self.cancels.borrow_mut().push(orders.len());
                match orders.as_slice() {
                    [one] if one.id.starts_with("0x") => self.cancel_by_client_id(&one.id),
                    _ => self.cancel_all(orders.iter().map(|order| order.id.parse().unwrap())),
                }
            }
            Command::Query {
                query:
                    Query::OrderByClientId {
                        client_order_id, ..
                    },
                ..
            } => Some(self.look_up(client_order_id)),
            Command::Query {
                query:
                    Query::Fills {
                        order_id: Some(ids),
                        from_ms: Some(_),
                        limit: None,
                        ..
                    },
                ..
            } => Some(self.read_fills(ids)),
            Command::Venue {
                action: VenueAction::ReadPositions,
                ..
            } if self.positions_fail.get() => Some(Err(unknown())),
            Command::Venue {
                action: VenueAction::ReadPositions,
                ..
            } => {
                self.tells_time();
                Some(Ok("null".into()))
            }
            Command::Venue {
                action: VenueAction::RefreshOrders { symbols: None },
                ..
            } => {
                self.lists.set(self.lists.get() + 1);
                let asked = executor::now_ms() + 0.5;
                if self.lists_fail.get() {
                    self.lists_asked.borrow_mut().push(asked);
                } else {
                    self.list_arrives(asked);
                }
                Some(Ok("null".into()))
            }
            other => panic!("the grid must not send {other:?}"),
        };
        let mut ms = 10;
        if let Command::Query {
            query: Query::OrderByClientId {
                client_order_id, ..
            },
            ..
        } = &command
            && self.rows.borrow().values().any(|row| {
                row.client_id == *client_order_id && row.kind == Kind::Stop && !row.waiting
            })
        {
            ms += self.stop_lookups_take.get();
            let slow = u32::from(self.stop_lookups_take.get() > 0);
            self.slow_stop_lookups
                .set(self.slow_stop_lookups.get() + slow);
        }
        if let Command::PlaceOrders { orders, .. } = &command
            && kind(&orders[0]) == Kind::Market
        {
            ms += self.closes_take.get();
        }
        if let Command::PlaceOrders { orders, .. } = &command
            && kind(&orders[0]) == Kind::Stop
        {
            ms += self.stops_take.borrow_mut().pop_front().unwrap_or(0);
        }
        let looks = matches!(
            command,
            Command::Query {
                query: Query::OrderByClientId { .. },
                ..
            }
        );
        let looking = looks.then(|| self.looking.clone());
        if let Some(looking) = &looking {
            let (at_once, most) = looking.get();
            looking.set((at_once + 1, most.max(at_once + 1)));
        }
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            if let Some(looking) = looking {
                let (at_once, most) = looking.get();
                looking.set((at_once - 1, most));
            }
            match answer {
                Some(answer) => answer,
                None => std::future::pending().await,
            }
        })
    }
    fn cancel_own_orders(
        &self,
        command: Command,
        _: Option<&str>,
        sent: Option<Sent>,
    ) -> CommandFuture {
        let (waits, answer) = (self.cancels_wait.get(), self.command(command));
        Box::pin(async move {
            if waits > 0 {
                tokio::time::sleep(Duration::from_millis(waits)).await;
            }
            sent.expect("the grid asks when it leaves")();
            answer.await
        })
    }
    fn emit(&self, op: &str, data: String) {
        self.emits
            .borrow_mut()
            .push((op.to_owned(), serde_json::from_str(&data).unwrap()));
    }
    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        safe_cex_engine::Capabilities::BASE
    }
}

pub struct Host {
    pub refusal: RefCell<Option<String>>,
    pub min_notional: Cell<f64>,
    pub equity: Cell<f64>,
    pub taker_fee: Cell<f64>,
}

impl GridHost for Host {
    fn context(&self, _: &str) -> Result<PlanContext, String> {
        Ok(PlanContext {
            market: MarketRules {
                price_tick: 0.1,
                price_digits: None,
                amount_step: 0.001,
                min_amount: 0.0,
                min_notional: self.min_notional.get(),
                contract_size: 1.0,
            },
            fees: Fees {
                maker: 0.0002,
                taker: self.taker_fee.get(),
            },
            margin: Margin::Cross {
                equity: self.equity.get(),
            },
            maintenance_rate: 0.01,
            open_orders_left: None,
        })
    }
    fn refuses_start(&self, _: &str) -> Option<String> {
        self.refusal.borrow().clone()
    }
}

pub struct Grid {
    pub sim: Rc<Sim>,
    pub host: Rc<Host>,
    pub factory: GridFactory,
    pub cx: AlgoCx,
}

/// Five levels from 900 to 1,000, one unit each, stopped where the full grid loses 1,000.
pub fn params() -> GridParams {
    GridParams {
        side: GridSide::Long,
        lower: 900.0,
        upper: 1_000.0,
        levels: 5,
        spacing: Spacing::Arithmetic,
        size: 5.0,
        max_loss: 1_000.0,
    }
}

impl Grid {
    pub fn at(mark: f64) -> Self {
        let sim = Rc::new(Sim::default());
        {
            let mut store = sim.store.borrow_mut();
            store.venue = "hyperliquid".into();
            store.markets = HashMap::from([(SYMBOL.to_owned(), market())]);
            store.loaded = Some(Loaded {
                positions: true,
                positions_complete: true,
                orders: true,
                ..Loaded::default()
            });
        }
        sim.quote(mark);
        let cx = AlgoCx::new(sim.clone(), Scope::new());
        let host = Rc::new(Host {
            refusal: RefCell::default(),
            min_notional: Cell::new(10.0),
            equity: Cell::new(100_000.0),
            taker_fee: Cell::new(0.0005),
        });
        let factory = GridFactory::new(cx.clone(), host.clone());
        Self {
            sim,
            host,
            factory,
            cx,
        }
    }

    /// The same account on another server, which knows only what the client saved.
    pub fn moved(self) -> Self {
        self.cx.scope.dispose();
        let cx = AlgoCx::new(self.sim.clone(), Scope::new());
        let factory = GridFactory::new(cx.clone(), self.host.clone());
        Self {
            factory,
            cx,
            ..self
        }
    }

    /// A saved copy may be given unpacked, as [`saved`] returns it.
    pub fn op(&self, op: &str, mut data: Value) -> Result<(), String> {
        if op == "grid:state" {
            for row in data.as_array_mut().unwrap() {
                row["saved"] = pack(&row["saved"]);
            }
        }
        self.factory.handle(op, &data.to_string(), &self.cx)
    }

    pub fn start_json(&self, params: GridParams) -> Value {
        let context = self.host.context(SYMBOL).unwrap();
        let plan = plan(&params, &context).map_or(Value::Null, |plan| plan_json(&plan));
        json!({
            "id": "g",
            "symbol": SYMBOL,
            "side": if params.side == GridSide::Long { "long" } else { "short" },
            "lower": params.lower,
            "upper": params.upper,
            "levels": params.levels,
            "spacing": "arithmetic",
            "size": params.size,
            "maxLoss": params.max_loss,
            "plan": plan,
        })
    }

    pub fn start(&self) {
        self.op("grid:start", self.start_json(params())).unwrap();
    }

    pub fn state(&self) -> Value {
        if let Some(state) = self.factory.active_grids().pop() {
            return state;
        }
        let emits = self.sim.emits.borrow();
        let last = emits.iter().rev().find(|(op, _)| op == "grid:complete");
        last.expect("the grid ended").1.clone()
    }

    /// `(status, reason)`.
    pub fn status(&self) -> (String, String) {
        let state = self.state();
        let text = |field: &str| state[field].as_str().unwrap_or("").to_owned();
        (text("status"), text("reason"))
    }

    pub fn level_prices(&self) -> Vec<f64> {
        let mut prices: Vec<f64> = self
            .sim
            .open(Kind::Level)
            .iter()
            .map(|(_, row)| row.price)
            .collect();
        prices.sort_by(f64::total_cmp);
        prices
    }
}

fn market() -> Market {
    let range = || MinMax {
        min: 0.001,
        max: 1e9,
    };
    Market {
        id: SYMBOL.into(),
        symbol: SYMBOL.into(),
        pretty_symbol: None,
        base: SYMBOL.into(),
        quote: "USDC".into(),
        active: true,
        precision: Precision {
            amount: 0.001,
            price: 0.1,
        },
        limits: Limits {
            amount: range(),
            leverage: range(),
            price: None,
        },
        contract_size: None,
        is_expiring: None,
        is_inverse: None,
        is_spot: None,
        is_perpetual: None,
        is_read_only: None,
        isolated_only: None,
        reduce_only_market: true,
        taker_fee: None,
        maker_fee: None,
    }
}

pub fn now_ms() -> f64 {
    executor::now_ms()
}

pub async fn wait(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

/// Runs `test` on a paused clock that the grid's own clock follows.
pub async fn run(test: impl Future<Output = ()>) {
    LocalSet::new()
        .run_until(async {
            let _clock = ClockGuard::new();
            test.await;
        })
        .await;
}

struct Clock {
    start: tokio::time::Instant,
}

impl executor::Executor for Clock {
    fn spawn(&self, task: executor::LocalFuture<()>) -> executor::TaskHandle {
        executor::TaskHandle::new(tokio::task::spawn_local(task).abort_handle())
    }
    fn sleep(&self, ms: f64) -> executor::LocalFuture<()> {
        Box::pin(tokio::time::sleep(Duration::from_secs_f64(
            ms.max(0.0) / 1000.0,
        )))
    }
    fn monotonic_ms(&self) -> f64 {
        self.start.elapsed().as_secs_f64() * 1000.0
    }
    fn now_ms(&self) -> f64 {
        1_700_000_000_000.0 + self.monotonic_ms()
    }
}

struct ClockGuard(Option<Rc<dyn executor::Executor>>);

impl ClockGuard {
    fn new() -> Self {
        let start = tokio::time::Instant::now();
        Self(executor::set_current(Some(Rc::new(Clock { start }))))
    }
}

impl Drop for ClockGuard {
    fn drop(&mut self) {
        executor::set_current(self.0.take());
    }
}
