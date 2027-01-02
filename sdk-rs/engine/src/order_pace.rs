//! Spaces a many-order placement inside its exchange's documented order limit (TEAL-1219).
//! A venue with no batch call sends each order on its own, and past the limit the rest are
//! refused or left unconfirmed. Single orders, cancels and reads never wait here, but a single
//! order the venue has to split into many lots does. Market orders go ahead of resting ones, so
//! closing positions never waits behind a scaled order.
//!
//! A cancel of everything on a symbol ends such a placement first: its unsent orders are never
//! sent, the one in flight is answered, and only then does the cancel run, so it covers that one.

use crate::model::{OrderType, PlaceOrderOpts};
use crate::{Command, CommandId, Outcome, TimerId, VenueError};

/// Why a stopped placement's remaining orders were not sent, ending "weren’t sent because".
pub(crate) const CANCELLED: &str = "you cancelled the orders";
pub(crate) const OUT_OF_TIME: &str = "time ran out";

/// Whether a placement's next order may go.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OrderTurn<W = TimerId> {
    Go,
    /// Ask again when this timer fires (inside the pace: after this many ms).
    Wait(W),
    /// None of its remaining orders may be sent, and why.
    Stop(&'static str),
}

/// Ends a part-sent placement: `placed` of `orders` went in and `unsent` never left.
pub fn stopped_early(placed: usize, orders: usize, unsent: usize, reason: &str) -> VenueError {
    let mut error = VenueError::new(format!(
        "Placed {placed} of {orders} orders. {unsent} weren’t sent because {reason}."
    ));
    error.presents = true;
    if placed == 0 {
        error = error.outcome(Outcome::NotSent);
    }
    error
}

/// Ends a placement whose last `unsent` of `orders` never left, as the trader cancelled them
/// (`Venue::drop_unsent_openings`).
pub fn cancelled_unsent(placed: usize, orders: usize, unsent: usize) -> VenueError {
    if orders != 1 {
        return stopped_early(placed, orders, unsent, CANCELLED);
    }
    let text = format!("The order wasn’t sent because {CANCELLED}.");
    let mut error = VenueError::new(text).outcome(Outcome::NotSent);
    error.presents = true;
    error
}

/// Whether a cancel of everything on `symbol` (empty: the account) covers this unsent order. One
/// that only closes or protects a position still goes out.
pub fn opens_on(store: &crate::Store, order: &PlaceOrderOpts, symbol: &str) -> bool {
    (symbol.is_empty() || order.symbol == symbol)
        && !crate::order_minimum::closing(order, store.market(&order.symbol))
}

/// How fast one exchange takes a placement's orders: `free` at once, then one per `gap_ms`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OrderLimit {
    free: u32,
    /// How many more market orders may go at once, past what resting ones leave.
    market: u32,
    gap_ms: f64,
}
impl OrderLimit {
    /// The exchange allows `orders` in any `window_ms`. About 12% of them go at once and the rest
    /// at 60% of the rate, which leaves the last quarter for cancels, reads, single orders and
    /// closes.
    pub const fn per(orders: u32, window_ms: u32) -> Self {
        Self {
            free: orders * 12 / 100,
            market: Self::market(orders),
            gap_ms: (window_ms * 10).div_ceil(orders * 6) as f64,
        }
    }

    /// The exchange counts orders up to `limit` and takes `per_second` back off the count: 70%
    /// go at once, then only as many as it forgets.
    pub const fn counter(limit: u32, per_second: f64) -> Self {
        Self {
            free: limit * 70 / 100,
            market: Self::market(limit),
            gap_ms: 1_000. / per_second,
        }
    }

    /// No spacing: the venue only wants a cancel of everything to end a placement it still has
    /// orders of to send (`Cx::placement_over`).
    pub const UNSPACED: Self = Self {
        free: 0,
        market: 0,
        gap_ms: 0.,
    };

    pub(crate) fn spaces(&self) -> bool {
        self.gap_ms > 0.
    }

    const fn market(limit: u32) -> u32 {
        if limit < 17 { 1 } else { limit * 12 / 100 }
    }
}

/// What one order may send at once: its entry, stop-loss and take-profit. More are its lots.
const ONE_ORDER_REQUESTS: u32 = 3;

/// The most requests one planned command holds, its own context aside.
pub const MAX_PLANNED_ORDERS: usize = 255;

/// Why a command needing `orders` requests is refused whole when only `most` can go at once.
/// Trying again cannot help, so it says what does.
pub fn too_many_orders(venue: &str, most: usize, orders: usize) -> Option<String> {
    (orders > most).then(|| {
        format!(
            "Up to {most} {venue} orders can go at once and this needs {orders}. Use fewer orders."
        )
    })
}

struct Placement {
    command: CommandId,
    /// How many more requests it may send without a turn.
    at_once: u32,
    several: bool,
    /// At least one of its orders can rest, so a cancel covers it.
    rests: bool,
    /// At least one of its orders may open a position.
    opens: bool,
    /// An order that took a turn may have been sent.
    spaced: bool,
    symbols: Vec<String>,
    deadline: Option<f64>,
    stopped: bool,
}
impl Placement {
    fn over(&self, now: f64) -> Option<&'static str> {
        // One order's own stop and target still go out: its entry may have filled.
        if self.at_once > 0 {
            None
        } else if self.stopped {
            Some(CANCELLED)
        } else {
            self.deadline
                .is_some_and(|at| now >= at)
                .then_some(OUT_OF_TIME)
        }
    }
}

#[derive(Default)]
pub(crate) struct OrderPace {
    pub(crate) limit: Option<OrderLimit>,
    /// Live placements.
    commands: Vec<Placement>,
    /// When every order sent so far, `gap_ms` apart, would have gone out.
    paced_to: f64,
    /// Cancels waiting for the placements they stopped, with the caller-wait receipt each carries.
    held: Vec<(Command, Option<u64>, Vec<CommandId>)>,
    /// The timer of the venue whose next order waits for its turn (`Cx::order_turn`).
    pub(crate) turn: Option<TimerId>,
}
impl OrderPace {
    /// Notes a placement; `live` says which noted commands still run.
    pub(crate) fn note(
        &mut self,
        command: CommandId,
        orders: &[PlaceOrderOpts],
        deadline: Option<f64>,
        live: impl Fn(CommandId) -> bool,
    ) {
        self.commands
            .retain(|held| held.command != command && live(held.command));
        let several = orders.len() > 1;
        let mut symbols: Vec<String> = Vec::new();
        for order in orders {
            if !symbols.contains(&order.symbol) {
                symbols.push(order.symbol.clone());
            }
        }
        self.commands.push(Placement {
            command,
            at_once: if several { 0 } else { ONE_ORDER_REQUESTS },
            several,
            rests: orders.iter().any(|order| order.kind != OrderType::Market),
            opens: orders.iter().any(|order| {
                use OrderType::{StopLoss, TakeProfit, TrailingStopLoss};
                !matches!(order.kind, StopLoss | TakeProfit | TrailingStopLoss)
                    && order.reduce_only != Some(true)
                    && order.close != Some(true)
            }),
            spaced: false,
            symbols,
            deadline,
            stopped: false,
        });
    }

    /// Takes `command`'s next turn, or says when to ask again or that it is over.
    pub(crate) fn take_turn(&mut self, command: CommandId, now: f64) -> OrderTurn<f64> {
        let Some(limit) = self.limit else {
            return OrderTurn::Go;
        };
        let Some(own) = (self.commands.iter_mut()).find(|held| held.command == command) else {
            return OrderTurn::Go;
        };
        if let Some(reason) = own.over(now) {
            return OrderTurn::Stop(reason);
        }
        let paced_to = self.paced_to.max(now) + limit.gap_ms;
        if own.at_once > 0 {
            own.at_once -= 1;
        } else {
            let free = limit.free + if own.rests { 0 } else { limit.market };
            let turn = paced_to - (f64::from(free) + 1.) * limit.gap_ms;
            if turn >= now + 1. {
                return OrderTurn::Wait(turn - now);
            }
            own.spaced = true;
        }
        self.paced_to = paced_to;
        OrderTurn::Go
    }

    /// Whether `command` is a spaced placement of several orders, which others must not wait for.
    pub(crate) fn is_ladder(&self, command: CommandId) -> bool {
        self.limit.is_some()
            && (self.commands.iter())
                .any(|held| held.command == command && held.several && held.rests)
    }

    /// Why `command` may send nothing more, without taking its turn.
    pub(crate) fn over(&self, command: CommandId, now: f64) -> Option<&'static str> {
        self.limit?;
        let mut own = self.commands.iter().filter(|held| held.command == command);
        own.next()?.over(now)
    }

    /// Why none of `command`'s orders may be sent when none has been: a cancel of everything came
    /// after it. `over` lets a single order go on, for its own stop and target.
    pub(crate) fn dropped(&self, command: CommandId) -> Option<&'static str> {
        let mut own = self.commands.iter().filter(|held| held.command == command);
        own.next()?.stopped.then_some(CANCELLED)
    }

    /// `command`'s unsent orders are never sent.
    pub(crate) fn stop(&mut self, command: CommandId) {
        for held in &mut self.commands {
            held.stopped |= held.command == command;
        }
    }

    /// Stops the placements a cancel of `symbol` (empty: every symbol) covers and names those it
    /// must wait for: spaced ones with an order that may have been sent. Market orders run on, as
    /// a close must still go out, and so do one order's stop and target.
    pub(crate) fn stop_covered(
        &mut self,
        symbol: &str,
        live: impl Fn(CommandId) -> bool,
    ) -> Vec<CommandId> {
        let Some(limit) = self.limit else {
            return Vec::new();
        };
        (self.commands.iter_mut())
            .filter(|held| held.rests && live(held.command))
            // Unspaced, one that only closes is soon out, and it stays.
            .filter(|held| limit.spaces() || held.opens)
            .filter(|held| symbol.is_empty() || held.symbols.iter().any(|own| own == symbol))
            .filter_map(|held| {
                held.stopped = true;
                held.spaced.then_some(held.command)
            })
            .collect()
    }

    pub(crate) fn hold(&mut self, cancel: Command, receipt: Option<u64>, behind: Vec<CommandId>) {
        self.held.push((cancel, receipt, behind));
    }

    /// Whether a waiting cancel carries this caller-wait receipt.
    pub(crate) fn carries(&self, receipt: u64) -> bool {
        self.held.iter().any(|(_, held, _)| *held == Some(receipt))
    }

    /// The cancels whose placements have all ended, in arrival order.
    pub(crate) fn ready(
        &mut self,
        live: impl Fn(CommandId) -> bool,
    ) -> Vec<(Command, Option<u64>)> {
        self.held
            .extract_if(.., |(_, _, behind)| !behind.iter().any(|id| live(*id)))
            .map(|(cancel, receipt, _)| (cancel, receipt))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn orders(kind: OrderType, symbols: &[&str]) -> Vec<PlaceOrderOpts> {
        (symbols.iter())
            .map(|symbol| {
                let order = r#"{"symbol":"","type":"limit","side":"buy","amount":1,"price":1}"#;
                let mut order: PlaceOrderOpts = serde_json::from_str(order).unwrap();
                order.kind = kind;
                order.symbol = (*symbol).into();
                order
            })
            .collect()
    }
    fn limits(count: usize) -> Vec<PlaceOrderOpts> {
        orders(OrderType::Limit, &vec!["A"; count])
    }
    fn paced(limit: OrderLimit) -> OrderPace {
        OrderPace {
            limit: Some(limit),
            ..OrderPace::default()
        }
    }

    /// When each of `orders` goes out if every answer is instant.
    fn sent(limit: OrderLimit, orders: usize) -> Vec<f64> {
        let mut pace = paced(limit);
        pace.note(1, &limits(orders), None, |_| true);
        let mut now = 1_000.;
        (0..orders)
            .map(|_| {
                while let OrderTurn::Wait(ms) = pace.take_turn(1, now) {
                    assert!(ms > 0.);
                    now += ms;
                }
                now
            })
            .collect()
    }

    #[test]
    fn no_window_holds_more_than_the_exchange_allows() {
        for (orders, window) in [
            (5, 5_000),
            (10, 1_000),
            (100, 10_000),
            (200, 10_000),
            (300, 10_000),
            (300, 60_000),
            (500, 60_000),
        ] {
            let sent = sent(OrderLimit::per(orders, window), 700);
            for (first, start) in sent.iter().enumerate() {
                let within = (sent[first..].iter())
                    .take_while(|at| **at < start + f64::from(window))
                    .count();
                assert!(within <= orders as usize * 8 / 10, "{within} of {orders}");
            }
        }
    }

    #[test]
    fn a_counter_never_reaches_its_limit() {
        let sent = sent(OrderLimit::counter(60, 1.), 340);
        for (index, at) in sent.iter().enumerate() {
            let count = (index + 1) as f64 - (at - sent[0]) / 1_000.;
            assert!(count < 45., "{count}");
        }
    }

    #[test]
    fn only_several_orders_or_one_in_many_lots_wait() {
        let mut pace = paced(OrderLimit::per(5, 5_000));
        pace.note(1, &limits(1), None, |_| true);
        pace.note(2, &limits(3), None, |_| true);
        let waits = |turn| matches!(turn, OrderTurn::Wait(_));
        assert_eq!(pace.take_turn(2, 0.), OrderTurn::Go);
        assert!(waits(pace.take_turn(2, 0.)));
        assert!(
            (0..3).all(|_| pace.take_turn(1, 0.) == OrderTurn::Go),
            "one order, its stop-loss and its take-profit"
        );
        assert!(waits(pace.take_turn(1, 0.)), "one order's further lots");
        assert_eq!(pace.take_turn(3, 0.), OrderTurn::Go, "another command");
        assert!(pace.is_ladder(2) && !pace.is_ladder(1) && !pace.is_ladder(3));
        pace.note(4, &limits(2), None, |held| held != 2);
        let noted: Vec<_> = pace.commands.iter().map(|held| held.command).collect();
        assert_eq!(noted, [1, 4]);
    }

    /// Where orders are not spaced, a cancel of everything still ends a placement that opens, a
    /// single unsent order included, and leaves one that only closes.
    #[test]
    fn an_unspaced_placement_ends_with_a_cancel_of_everything() {
        let mut pace = paced(OrderLimit::UNSPACED);
        pace.note(1, &limits(40), None, |_| true);
        assert!((0..30).all(|_| pace.take_turn(1, 0.) == OrderTurn::Go));
        let mut closing = limits(2);
        (closing.iter_mut()).for_each(|order| order.reduce_only = Some(true));
        pace.note(2, &closing, None, |_| true);
        pace.note(3, &limits(1), None, |_| true);
        pace.stop_covered("A", |_| true);
        assert_eq!(pace.over(1, 0.), Some(CANCELLED));
        assert_eq!((pace.over(2, 0.), pace.dropped(2)), (None, None));
        assert_eq!((pace.over(3, 0.), pace.dropped(3)), (None, Some(CANCELLED)));
    }

    #[test]
    fn a_cancel_stops_only_the_ladders_it_covers() {
        let mut pace = paced(OrderLimit::per(5, 5_000));
        pace.note(1, &limits(2), None, |_| true);
        pace.note(2, &orders(OrderType::Limit, &["B", "B"]), None, |_| true);
        pace.note(3, &limits(1), None, |_| true);
        let closes = orders(OrderType::Market, &["A", "A"]);
        pace.note(4, &closes, None, |_| true);
        assert!(
            pace.stop_covered("A", |_| true).is_empty(),
            "nothing of it was sent, so there is nothing to wait for"
        );
        assert_eq!(pace.take_turn(1, 0.), OrderTurn::Stop(CANCELLED));
        assert_eq!(pace.take_turn(2, 0.), OrderTurn::Go);
        assert_eq!(pace.stop_covered("", |id| id != 1), [2]);
        assert_eq!(pace.take_turn(4, 0.), OrderTurn::Go, "a close runs on");
        assert!((0..3).all(|_| pace.take_turn(3, 0.) == OrderTurn::Go));
        assert_eq!(
            pace.take_turn(3, 0.),
            OrderTurn::Stop(CANCELLED),
            "one order's further lots"
        );
        pace.limit = None;
        assert!(pace.stop_covered("", |_| true).is_empty());
    }

    /// Sends `ladder` as fast as it may from 0 and `close` from `at`, both until `until`, and
    /// returns when each order went and the longest the close waited for one.
    fn both(
        limit: OrderLimit,
        close: Vec<PlaceOrderOpts>,
        at: f64,
        until: f64,
    ) -> (Vec<f64>, Vec<f64>) {
        let mut pace = paced(limit);
        pace.note(1, &limits(1_000), None, |_| true);
        let (mut ladder, mut closes) = (Vec::new(), Vec::new());
        for now in (0..until as u32).map(f64::from) {
            while pace.take_turn(1, now) == OrderTurn::Go {
                ladder.push(now);
            }
            if now == at {
                pace.note(2, &close, None, |_| true);
            }
            while now >= at && pace.take_turn(2, now) == OrderTurn::Go {
                closes.push(now);
            }
        }
        (ladder, closes)
    }

    #[test]
    fn a_close_never_waits_behind_a_ladder() {
        for limit in [
            OrderLimit::per(5, 5_000),
            OrderLimit::per(10, 1_000),
            OrderLimit::per(100, 10_000),
            OrderLimit::per(300, 10_000),
            OrderLimit::counter(60, 1.),
        ] {
            let at = (limit.gap_ms * 20.).ceil();
            let until = at + limit.gap_ms * 60.;
            for (close, at_once) in [
                (orders(OrderType::Market, &["A", "B"]), limit.market),
                (orders(OrderType::Market, &["A"]), ONE_ORDER_REQUESTS),
            ] {
                let (ladder, closes) = both(limit, close, at, until);
                let first = closes.iter().take_while(|sent| **sent == at).count();
                assert!(first >= at_once as usize, "{limit:?}: {closes:?}");
                let waits = ladder.iter().filter(|sent| **sent > at).count();
                assert_eq!(waits, 0, "the ladder waits for the close: {limit:?}");
                for pair in closes[first..].windows(2) {
                    assert!(pair[1] - pair[0] <= limit.gap_ms + 1., "at the full rate");
                }
            }
        }
    }

    #[test]
    fn a_ladder_and_a_close_together_stay_inside_the_limit() {
        for (orders_in, window) in [(10, 1_000), (100, 10_000), (300, 10_000), (500, 60_000)] {
            let limit = OrderLimit::per(orders_in, window);
            for close in [&["A", "B"][..], &["A"]] {
                let close = orders(OrderType::Market, close);
                let (mut all, closes) = both(limit, close, 5_000., f64::from(window) * 3.);
                all.extend(closes);
                all.sort_by(f64::total_cmp);
                let most = (all.iter().enumerate())
                    .map(|(first, start)| {
                        all[first..].partition_point(|at| *at < start + f64::from(window))
                    })
                    .max();
                assert!(most <= Some(orders_in as usize), "{most:?} of {orders_in}");
            }
        }
        let close = orders(OrderType::Market, &["A"]);
        let (ladder, closes) = both(OrderLimit::counter(60, 1.), close, 5_000., 120_000.);
        let mut all = [ladder, closes].concat();
        all.sort_by(f64::total_cmp);
        let mut count: f64 = 0.;
        let mut last = 0.;
        for at in all {
            count = (count - (at - last) / 1_000.).max(0.) + 1.;
            last = at;
            assert!(count < 60., "{count}");
        }
    }

    #[test]
    fn a_held_cancel_goes_once_every_placement_it_stopped_has_ended() {
        let mut pace = OrderPace::default();
        let cancel = Command::CancelSymbolOrders {
            command: 9,
            symbol: "A".into(),
        };
        pace.hold(cancel, Some(5), vec![1, 2]);
        assert!(pace.carries(5) && !pace.carries(6));
        assert!(pace.ready(|id| id == 2).is_empty());
        assert_eq!(pace.ready(|_| false).len(), 1);
        assert!(!pace.carries(5));
    }

    #[test]
    fn a_placement_past_its_callers_deadline_sends_nothing_more() {
        let mut pace = paced(OrderLimit::per(10, 1_000));
        pace.note(1, &limits(2), Some(100.), |_| true);
        assert_eq!(pace.take_turn(1, 99.), OrderTurn::Go);
        assert_eq!(pace.take_turn(1, 100.), OrderTurn::Stop(OUT_OF_TIME));
        pace.note(2, &limits(1), Some(100.), |_| true);
        assert_eq!(pace.take_turn(2, 100.), OrderTurn::Go, "its stop");
    }
}
