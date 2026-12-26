//! Spaces a many-order placement inside its exchange's documented order limit (TEAL-1219).
//! A venue with no batch call sends each order on its own, and past the limit the rest are
//! refused or left unconfirmed. Single orders, cancels and reads never wait here, but a single
//! order the venue has to split into many lots does.

use crate::CommandId;

/// How fast one exchange takes a placement's orders: `free` at once, then one per `gap_ms`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OrderLimit {
    free: u32,
    gap_ms: f64,
}
impl OrderLimit {
    /// The exchange allows `orders` in any `window_ms`. About 12% of them go at once and the rest
    /// at 60% of the rate, which leaves the last quarter for cancels, reads and single orders.
    pub const fn per(orders: u32, window_ms: u32) -> Self {
        Self {
            free: orders * 12 / 100,
            gap_ms: (window_ms * 10).div_ceil(orders * 6) as f64,
        }
    }

    /// The exchange counts orders up to `limit` and takes `per_second` back off the count: 70%
    /// go at once, then only as many as it forgets.
    pub const fn counter(limit: u32, per_second: f64) -> Self {
        Self {
            free: limit * 70 / 100,
            gap_ms: 1_000. / per_second,
        }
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

#[derive(Default)]
pub(crate) struct OrderPace {
    pub(crate) limit: Option<OrderLimit>,
    /// Live placements, each with how many more requests it may send without a turn.
    commands: Vec<(CommandId, u32)>,
    /// When every order sent so far, `gap_ms` apart, would have gone out.
    paced_to: f64,
}
impl OrderPace {
    /// Notes a placement of `orders` orders; `live` says which noted commands still run.
    pub(crate) fn note(
        &mut self,
        command: CommandId,
        orders: usize,
        live: impl Fn(CommandId) -> bool,
    ) {
        self.commands
            .retain(|(held, _)| *held != command && live(*held));
        let at_once = if orders > 1 { 0 } else { ONE_ORDER_REQUESTS };
        self.commands.push((command, at_once));
    }

    /// Takes `command`'s next turn, or says when to ask again.
    pub(crate) fn take_turn(&mut self, command: CommandId, now: f64) -> Option<f64> {
        let limit = self.limit?;
        let (_, at_once) = (self.commands.iter_mut()).find(|(held, _)| *held == command)?;
        if *at_once > 0 {
            *at_once -= 1;
            return None;
        }
        let paced_to = self.paced_to.max(now) + limit.gap_ms;
        let turn = paced_to - (f64::from(limit.free) + 1.) * limit.gap_ms;
        if turn >= now + 1. {
            return Some(turn);
        }
        self.paced_to = paced_to;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// When each of `orders` goes out if every answer is instant.
    fn sent(limit: OrderLimit, orders: usize) -> Vec<f64> {
        let mut pace = OrderPace {
            limit: Some(limit),
            ..OrderPace::default()
        };
        pace.note(1, orders, |_| true);
        let mut now = 1_000.;
        (0..orders)
            .map(|_| {
                while let Some(at) = pace.take_turn(1, now) {
                    assert!(at > now);
                    now = at;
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
        let mut pace = OrderPace {
            limit: Some(OrderLimit::per(5, 5_000)),
            ..OrderPace::default()
        };
        pace.note(1, 1, |_| true);
        pace.note(2, 3, |_| true);
        assert!(pace.take_turn(2, 0.).is_none());
        assert!(pace.take_turn(2, 0.).is_some());
        assert!(
            (0..3).all(|_| pace.take_turn(1, 0.).is_none()),
            "one order, its stop-loss and its take-profit"
        );
        assert!(pace.take_turn(1, 0.).is_some(), "one order's further lots");
        assert!(pace.take_turn(3, 0.).is_none(), "another command");
        pace.note(4, 2, |held| held != 2);
        assert_eq!(pace.commands, [(1, 0), (4, 0)]);
    }
}
