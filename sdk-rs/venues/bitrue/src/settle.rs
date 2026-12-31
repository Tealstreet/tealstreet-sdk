//! What the account stream did not show: how an order that left the open orders ended, and the
//! fills of a time without updates (TEAL-1447). Every trade is announced through the ledger the
//! stream's own executions use, so an amount both report is announced once.
use crate::account::{Request, terminal};
use crate::history::OrderTrade;
use crate::{Bitrue, Job, Pending};
use safe_cex_engine::backoff::Backoff;
use safe_cex_engine::execution::{
    ExecutionRounding, PricedInterval, QuantityInterval, scaled_quantity,
};
use safe_cex_engine::json::ArrayAt;
use safe_cex_engine::log::code;
use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::{Cx, Fill, Level, Method, TimerId, url};
use std::collections::{HashMap, HashSet, VecDeque};

/// The stream may still be about to say it, and a new order takes a moment to be listed.
const GRACE_MS: f64 = 2_000.0;
/// Between look-ups of one order.
const RETRY: Backoff = Backoff::new(2_000.0, 16, 30_000.0);
/// Answers that settle nothing before the order is reported as not known. A look-up that
/// failed says nothing and does not count.
const MAX_ANSWERS: u32 = 5;
const MAX_TRADES: usize = 1_000;
/// Open-order reads per 2 s account poll while the stream is down: markets with an order or a
/// position, and one of all the others.
const GAP_READS: usize = 2;

#[derive(Default)]
pub(crate) struct Settling {
    /// The account stream is up.
    pub(crate) live: bool,
    /// Orders not known to have ended, or still owed a look-up.
    tracked: HashMap<String, Tracked>,
    /// Look-ups that are due, on the order reads' lane.
    queue: VecDeque<String>,
    pub(crate) active: bool,
    /// The lane's last request was a look-up, so an order read goes next.
    yielded: bool,
    timer: Option<TimerId>,
    /// Markets whose open orders were not read since the stream last opened.
    gap: HashSet<String>,
    turn: usize,
    /// Markets whose open orders were read at least once: what was filled before is old.
    listed: HashSet<String>,
}
struct Tracked {
    symbol: String,
    conditional: bool,
    /// Filled before this client knew the order: never announced.
    floor: f64,
    /// The listed filled quantity already looked at.
    checked: f64,
    owed: Option<Owed>,
}
struct Owed {
    step: Step,
    answers: u32,
    failures: u32,
    due: f64,
}
#[derive(Clone, Copy)]
enum Step {
    /// How it ended.
    Order,
    /// The trades behind `executed`; `ended` is none for an order that is still open.
    Trades {
        ended: Option<OrderStatus>,
        executed: f64,
    },
}
/// One row of a complete open-order list.
pub(crate) struct Listed {
    pub(crate) id: String,
    pub(crate) filled: f64,
    pub(crate) conditional: bool,
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-9 * a.abs().max(b.abs())
}

impl Settling {
    pub(crate) fn tracks(&self, id: &str) -> bool {
        self.tracked.contains_key(id)
    }
    pub(crate) fn listed(&self, symbol: &str) -> bool {
        self.listed.contains(symbol)
    }
    pub(crate) fn waiting(&self) -> bool {
        !self.queue.is_empty()
    }
}

impl Bitrue {
    /// The stream opened: what it missed is read from every market's next order list.
    pub(crate) fn stream_live(&mut self, symbols: &[String]) {
        self.account.settling.live = true;
        self.account.settling.gap = symbols.iter().cloned().collect();
    }
    pub(crate) fn track_order(&mut self, id: &str, symbol: &str, conditional: bool, floor: f64) {
        if self.account.ended(id) {
            return;
        }
        self.account
            .settling
            .tracked
            .entry(id.to_owned())
            .or_insert_with(|| Tracked {
                symbol: symbol.to_owned(),
                conditional,
                floor,
                checked: floor,
                owed: None,
            });
    }
    fn owe(&mut self, cx: &mut Cx<'_, Pending>, id: &str, step: Step) {
        let due = cx.now + GRACE_MS;
        let Some(order) = self.account.settling.tracked.get_mut(id) else {
            return;
        };
        match &mut order.owed {
            // The end is known now: only its trades are still looked up.
            Some(owed) if matches!(step, Step::Trades { ended: Some(_), .. }) => owed.step = step,
            Some(_) => return,
            None => {
                order.owed = Some(Owed {
                    step,
                    answers: 0,
                    failures: 0,
                    due,
                })
            }
        }
        self.arm_settling(cx);
    }
    fn arm_settling(&mut self, cx: &mut Cx<'_, Pending>) {
        let settling = &mut self.account.settling;
        if let Some(timer) = settling.timer.take() {
            cx.clear_timer(timer);
        }
        let due = settling
            .tracked
            .iter()
            .filter(|(id, _)| !settling.queue.contains(id))
            .filter_map(|(_, order)| order.owed.as_ref().map(|owed| owed.due))
            .min_by(f64::total_cmp);
        settling.timer = due
            .filter(|due| due.is_finite())
            .map(|due| cx.set_timer((due - cx.now).max(0.0)));
    }
    pub(crate) fn settle_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        let settling = &mut self.account.settling;
        if settling.timer != Some(timer) {
            return false;
        }
        settling.timer = None;
        let mut due: Vec<_> = settling
            .tracked
            .iter()
            .filter(|(id, _)| !settling.queue.contains(id))
            .filter_map(|(id, order)| Some((order.owed.as_ref()?.due, id.clone())))
            .filter(|(due, _)| *due <= cx.now)
            .collect();
        due.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        settling.queue.extend(due.into_iter().map(|(_, id)| id));
        self.arm_settling(cx);
        self.start_order_lane(cx);
        true
    }
    /// Sends the next look-up, unless an order read waits and had to let the last one go first.
    pub(crate) fn next_settle(&mut self, cx: &mut Cx<'_, Pending>, reads_wait: bool) -> bool {
        if std::mem::take(&mut self.account.settling.yielded) && reads_wait {
            return false;
        }
        while let Some(id) = self.account.settling.queue.pop_front() {
            let Some(order) = self.account.settling.tracked.get_mut(&id) else {
                continue;
            };
            let Some(owed) = &mut order.owed else {
                continue;
            };
            // Out until its answer sets the next due time.
            owed.due = f64::INFINITY;
            let contract = url::encode(&order.symbol);
            let (path, at, request) = match owed.step {
                Step::Order => (
                    format!(
                        "/fapi/v2/order?contractName={contract}&orderId={}&conditionOrder={}",
                        url::encode(&id),
                        order.conditional
                    ),
                    None,
                    Request::Settle { id },
                ),
                Step::Trades { .. } => (
                    format!("/fapi/v2/myTrades?contractName={contract}&limit={MAX_TRADES}"),
                    Some(ArrayAt::EnvelopeField("data")),
                    Request::SettleTrades {
                        symbol: order.symbol.clone(),
                        id,
                        trades: Vec::new(),
                        unreadable: false,
                    },
                ),
            };
            self.account.settling.active = true;
            self.account.settling.yielded = true;
            self.send(cx, Method::Get, &path, None, at, Job::Account(request));
            return true;
        }
        false
    }

    /// A market's complete open-order list, read after `gap` or while the stream is down.
    pub(crate) fn settle_listed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: &str,
        rows: &[Listed],
        after_open: bool,
    ) {
        let settling = &mut self.account.settling;
        let initial = settling.listed.insert(symbol.to_owned());
        let missed = !settling.live || settling.gap.contains(symbol);
        if after_open {
            settling.gap.remove(symbol);
        }
        for row in rows {
            let floor = if initial { row.filled } else { 0.0 };
            self.track_order(&row.id, symbol, row.conditional, floor);
            let Some(order) = self.account.settling.tracked.get_mut(&row.id) else {
                continue;
            };
            let floor = order.floor;
            if missed
                && row.filled > order.checked
                && self.account.undelivered(&row.id, floor, row.filled) > 0.0
            {
                let step = Step::Trades {
                    ended: None,
                    executed: row.filled,
                };
                self.owe(cx, &row.id, step);
            }
        }
        let mut gone: Vec<_> = self
            .account
            .settling
            .tracked
            .iter()
            .filter(|(id, order)| order.symbol == symbol && !rows.iter().any(|row| row.id == **id))
            .map(|(id, _)| id.clone())
            .collect();
        gone.sort();
        for id in gone {
            // Its fills were owed while it was open: how it ended comes first now.
            if let Some(Owed { step, .. }) = self
                .account
                .settling
                .tracked
                .get_mut(&id)
                .and_then(|order| order.owed.as_mut())
                && matches!(step, Step::Trades { ended: None, .. })
            {
                *step = Step::Order;
            }
            self.owe(cx, &id, Step::Order);
        }
    }
    /// The stream or a list showed the order's end, with all it filled.
    pub(crate) fn order_ended(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        status: OrderStatus,
        filled: f64,
    ) {
        let Some(order) = self.account.settling.tracked.get(id) else {
            return;
        };
        if self.account.undelivered(id, order.floor, filled) > 0.0 {
            let ended = Some(status);
            let executed = filled;
            self.owe(cx, id, Step::Trades { ended, executed });
        } else {
            self.account.settling.tracked.remove(id);
        }
    }
    /// This client's cancel was accepted, which does not say what filled first. The stream's
    /// event does, or else a look-up: at once without a stream, or when a list shows it gone.
    pub(crate) fn own_cancel_ended(&mut self, cx: &mut Cx<'_, Pending>, id: &str) {
        self.remember_terminal(id);
        if !self.account.settling.live {
            self.owe(cx, id, Step::Order);
        }
    }

    fn settle_done(&mut self, cx: &mut Cx<'_, Pending>) {
        self.account.settling.active = false;
        self.arm_settling(cx);
        self.pace_order_lane(cx, 200.0);
    }
    pub(crate) fn settle_failed(&mut self, cx: &mut Cx<'_, Pending>, id: &str, code: Option<i64>) {
        // The venue answered about this order, as opposed to a limit, an outage or no answer.
        if code.is_some_and(|code| !matches!(code, 403 | 408 | 418 | 429 | 500..=599)) {
            return self.unsettled(cx, id);
        }
        if let Some(owed) = self.owed(id) {
            owed.failures = owed.failures.saturating_add(1);
            let delay = RETRY.delay(owed.failures);
            owed.due = cx.now + delay;
        }
        self.settle_done(cx);
    }
    fn owed(&mut self, id: &str) -> Option<&mut Owed> {
        self.account.settling.tracked.get_mut(id)?.owed.as_mut()
    }
    /// An answer that proves nothing yet. The last one reports the order as not known.
    fn unsettled(&mut self, cx: &mut Cx<'_, Pending>, id: &str) {
        let Some(owed) = self.owed(id) else {
            return self.settle_done(cx);
        };
        owed.answers += 1;
        if owed.answers < MAX_ANSWERS {
            owed.due = cx.now + RETRY.delay(owed.answers);
            return self.settle_done(cx);
        }
        let step = owed.step;
        let settling = &mut self.account.settling;
        let order = settling.tracked.get_mut(id).expect("an owed order");
        let symbol = order.symbol.clone();
        let message = match step {
            Step::Trades {
                ended: None,
                executed,
            } => {
                order.owed = None;
                order.checked = executed;
                format!(
                    "Your {symbol} order {id} filled further while account updates were missing, and Bitrue has not confirmed the price. Check your fills on Bitrue."
                )
            }
            Step::Trades { .. } => {
                settling.tracked.remove(id);
                format!(
                    "Your {symbol} order {id} has ended and at least part of it filled, but the amount or price is not known. Check your fills on Bitrue."
                )
            }
            Step::Order => {
                settling.tracked.remove(id);
                format!(
                    "Your {symbol} order {id} is no longer open, and whether it filled is not known. Check your fills on Bitrue."
                )
            }
        };
        // The code hosts show to the user.
        cx.event(
            Level::Warn,
            code::ORDER_PARTIALLY_FILLED,
            message,
            vec![("orderId", id.to_owned().into()), ("symbol", symbol.into())],
        );
        self.settle_done(cx);
    }
    /// The order's own row: its status, and what it filled in Bitrue's unit.
    pub(crate) fn settle_order(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        detail: Option<(OrderStatus, f64)>,
    ) {
        // The stream may have ended it while this read was out.
        let Some(owed) = self.owed(id) else {
            return self.settle_done(cx);
        };
        if matches!(owed.step, Step::Trades { .. }) {
            owed.due = cx.now;
            return self.settle_done(cx);
        }
        match detail {
            Some((status, executed)) if terminal(status) && executed > 0.0 => {
                owed.step = Step::Trades {
                    ended: Some(status),
                    executed,
                };
                owed.due = cx.now;
                self.settle_done(cx);
            }
            Some((OrderStatus::Canceled, _)) => {
                self.conclude(cx, id, OrderStatus::Canceled, 0.0);
                self.settle_done(cx);
            }
            _ => self.unsettled(cx, id),
        }
    }
    /// The market's recent trades, of which `trades` are this order's.
    pub(crate) fn settle_trades(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        trades: Option<Vec<OrderTrade>>,
    ) {
        let Some(order) = self.account.settling.tracked.get(id) else {
            return self.settle_done(cx);
        };
        let Some(Owed {
            step: Step::Trades { ended, executed },
            ..
        }) = order.owed
        else {
            // It left the list meanwhile: its end is looked up instead.
            if let Some(owed) = self.owed(id) {
                owed.due = cx.now;
            }
            return self.settle_done(cx);
        };
        let (symbol, floor) = (order.symbol.clone(), order.floor);
        let scale = cx
            .store
            .market(&symbol)
            .map_or(0.0, |m| m.contract_size.unwrap_or(m.precision.amount));
        let total: f64 = trades.iter().flatten().map(|trade| trade.contracts).sum();
        // Bitrue's own figures show both contracts and coins here (TEAL-1113).
        let whole = close(total * scale, executed) || close(total, executed);
        let Some(mut trades) = trades.filter(|_| whole && total > 0.0) else {
            return self.unsettled(cx, id);
        };
        trades.sort_by(|a, b| {
            let by_id = (a.id.len(), &a.id).cmp(&(b.id.len(), &b.id));
            a.time.total_cmp(&b.time).then(by_id)
        });
        // The stream's own arithmetic, so its interval ends and these are the same numbers.
        let rounding = ExecutionRounding::Significant15;
        let coins = |contracts| scaled_quantity(contracts, scale, rounding).unwrap_or(0.0);
        let mut contracts = 0.0;
        for trade in trades {
            let from = coins(contracts).max(floor);
            contracts += trade.contracts;
            let Ok(interval) = QuantityInterval::new(from, coins(contracts)) else {
                continue;
            };
            let delivery = PricedInterval::uniform(interval, trade.price, rounding)
                .and_then(|proof| self.account.execution(id, proof));
            if let Ok(Some(delivery)) = delivery
                && !close(delivery.amount() + executed, executed)
            {
                cx.fill(Fill {
                    id: Some(trade.id),
                    order_id: id.to_owned(),
                    symbol: symbol.clone(),
                    side: trade.side,
                    price: delivery.price(),
                    amount: delivery.amount(),
                });
            }
        }
        let filled = coins(contracts);
        self.account.delivered_to(id, filled);
        match ended {
            Some(status) => self.conclude(cx, id, status, filled),
            None => {
                let order = self.account.settling.tracked.get_mut(id).expect("tracked");
                order.owed = None;
                order.checked = executed;
            }
        }
        self.settle_done(cx);
    }
    /// The order's end, on the row this client last had of it, as the stream would show it.
    fn conclude(&mut self, cx: &mut Cx<'_, Pending>, id: &str, status: OrderStatus, filled: f64) {
        self.account.settling.tracked.remove(id);
        self.account.remember_terminal(id, status);
        let row = cx.store.order(id).or_else(|| cx.store.lost_order(id));
        let Some(mut row) = row.cloned().filter(|row| !terminal(row.status)) else {
            return;
        };
        row.status = status;
        row.filled = row.filled.max(filled).min(row.amount.max(filled));
        row.remaining = (row.amount - row.filled).max(0.0);
        cx.store.upsert_order(row);
    }

    /// The stream is down: orders are read with the account poll instead.
    pub(crate) fn poll_orders_in_gap(&mut self, cx: &mut Cx<'_, Pending>) {
        let account = &self.account;
        if account.settling.live || account.reading_orders() {
            return;
        }
        let ready = |symbol: &String| account.order_ready(symbol);
        let watched = self.watched_symbols(cx);
        let turn = account.settling.turn;
        let mut next: Vec<String> = watched
            .iter()
            .cycle()
            .skip(turn * GAP_READS % watched.len().max(1))
            .take(GAP_READS.min(watched.len()))
            .filter(|symbol| ready(symbol))
            .cloned()
            .collect();
        let others: Vec<_> = (cx.store.markets().iter())
            .map(|market| &market.symbol)
            .filter(|symbol| !watched.contains(symbol))
            .collect();
        if !others.is_empty() {
            let other = others[turn % others.len()];
            next.extend(ready(other).then(|| other.clone()));
        }
        self.account.settling.turn = turn.wrapping_add(1);
        if !next.is_empty() {
            self.refresh_orders(cx, next);
        }
    }
    /// Markets with an order that may still be open, or with a position.
    pub(crate) fn watched_symbols(&self, cx: &Cx<'_, Pending>) -> Vec<String> {
        let positions = cx.store.positions().iter();
        let held = positions.filter(|p| p.contracts != 0.0).map(|p| &p.symbol);
        let orders = self.account.settling.tracked.values().map(|o| &o.symbol);
        let mut symbols: Vec<_> = held.chain(orders).cloned().collect();
        symbols.sort();
        symbols.dedup();
        symbols
    }
}
