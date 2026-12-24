//! TEAL-1150: an order's send, answer, fills and position frames may reach the host in any order. Whatever the
//! order, the ledger never counts less than the venue may hold, and once all have arrived each order counts once.
//! The TypeScript twin is `packages/script-api-core/src/order/enforcedRiskReservations.test.ts`; a store-only host's
//! half is `src/landed_fills_tests.rs`.

use safe_cex_enforced_risk::reservations::{
    Reservations, absorb_fills, acknowledge_send, apply_venue_read, no_reservations,
    open_fill_journal, record_fill, reserve_send,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

const HELD: f64 = 5.0;

fn of<T: DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}

/// Side, leg, and how an opening moves the leg's signed position.
const DIRECTIONS: [(&str, &str, f64); 4] = [
    ("buy", "net", 1.0),
    ("sell", "net", -1.0),
    ("buy", "long", 1.0),
    ("sell", "short", 1.0),
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Arrival {
    Send(usize),
    Answer(usize),
    Fill(usize, usize),
    Frame(usize, usize),
}

struct Host {
    side: &'static str,
    leg: &'static str,
    sign: f64,
    state: Reservations,
    position: f64,
    clock: f64,
}

impl Host {
    fn new((side, leg, sign): (&'static str, &'static str, f64), held: f64) -> Self {
        Host {
            side,
            leg,
            sign,
            state: no_reservations(),
            position: sign * held,
            clock: 0.0,
        }
    }

    fn trade(&self, extra: Value) -> Value {
        let mut all = json!({
            "account": "main", "symbol": "SYM", "leg": self.leg, "side": self.side, "price": 100
        });
        let extra = extra.as_object().unwrap().clone();
        all.as_object_mut().unwrap().extend(extra);
        all
    }

    fn positions(&self) -> Value {
        json!({ self.leg: self.position })
    }

    fn tick(&mut self) -> f64 {
        self.clock += 1.0;
        self.clock
    }

    /// Every event ends in an absorb on the store's positions, as a host runs it.
    fn settle(&mut self, next: Reservations) {
        self.state = absorb_fills(&next, "main", "SYM", &of(self.positions()));
    }

    fn send(&mut self, order: usize, size: f64) {
        self.send_as(order, size, true);
    }

    fn send_as(&mut self, order: usize, size: f64, market: bool) {
        let at = self.tick();
        let send = self.trade(json!({
            "sendId": format!("s{order}"), "clientIds": [], "nativeSize": size, "marketFilled": market
        }));
        let reserved = reserve_send(&self.state, &of(send)).unwrap();
        let start = self.trade(json!({ "position": self.position, "at": at }));
        self.settle(open_fill_journal(&reserved, &of(start)));
    }

    fn answer(&mut self, order: usize) {
        let ack = json!({ "venueOrderIds": [format!("v{order}")], "readAfter": self.tick() });
        self.settle(acknowledge_send(
            &self.state,
            &format!("s{order}"),
            &of(ack),
        ));
    }

    fn fill(&mut self, order: usize, size: f64) {
        let at = self.tick();
        let fill = self
            .trade(json!({ "nativeSize": size, "orderId": format!("v{order}"), "heardAt": at }));
        self.settle(record_fill(&self.state, &of(fill), Some(self.position)));
    }

    fn frame(&mut self, size: f64) {
        self.position += self.sign * size;
        self.settle(self.state.clone());
    }

    /// A venue read listing no order, its positions holding `size`.
    fn read(&mut self, size: f64) {
        self.position = self.sign * size;
        let read = json!({ "issuedAt": self.tick(), "orders": [], "positions": self.positions() });
        self.settle(apply_venue_read(&self.state, "main", "SYM", &of(read)));
    }

    /// The position, what each send may still fill, and the heard fills it does not hold yet.
    fn counted(&self) -> f64 {
        let fills = || {
            self.state
                .journals
                .iter()
                .flat_map(|journal| &journal.fills)
        };
        let heard: f64 = fills().map(|fill| fill.signed_native.abs()).sum();
        let sends: f64 = self
            .state
            .sends
            .iter()
            .map(|send| {
                let own: f64 = fills()
                    .filter(|fill| fill.send_id.as_ref() == Some(&send.send_id))
                    .map(|fill| fill.signed_native.abs())
                    .sum();
                (send.terms.native_size - send.absorbed_native - own).max(0.0)
            })
            .sum();
        self.sign * self.position + heard + sends
    }

    fn is_empty(&self) -> bool {
        self.state.sends.is_empty() && self.state.journals.is_empty()
    }
}

fn arrivals_of(orders: &[Vec<f64>]) -> Vec<Arrival> {
    orders
        .iter()
        .enumerate()
        .flat_map(|(order, parts)| {
            let parts = (0..parts.len())
                .flat_map(move |part| [Arrival::Fill(order, part), Arrival::Frame(order, part)]);
            [Arrival::Send(order), Arrival::Answer(order)]
                .into_iter()
                .chain(parts)
        })
        .collect()
}

fn order_of(arrival: Arrival) -> usize {
    match arrival {
        Arrival::Send(order)
        | Arrival::Answer(order)
        | Arrival::Fill(order, _)
        | Arrival::Frame(order, _) => order,
    }
}

/// Every order the arrivals can come in, each order's send before the rest of its own.
fn arrival_orders(rest: &[Arrival], so_far: &mut Vec<Arrival>, visit: &mut impl FnMut(&[Arrival])) {
    if rest.is_empty() {
        visit(so_far);
    }
    for (i, next) in rest.iter().enumerate() {
        let is_send = matches!(next, Arrival::Send(_));
        if !is_send && !so_far.contains(&Arrival::Send(order_of(*next))) {
            continue;
        }
        let mut left = rest.to_vec();
        left.remove(i);
        so_far.push(*next);
        arrival_orders(&left, so_far, visit);
        so_far.pop();
    }
}

fn play(
    direction: (&'static str, &'static str, f64),
    orders: &[Vec<f64>],
    arrivals: &[Arrival],
) -> Option<String> {
    let mut host = Host::new(direction, HELD);
    let mut sent = HELD;
    for (i, arrival) in arrivals.iter().enumerate() {
        match *arrival {
            Arrival::Send(order) => {
                let size = orders[order].iter().sum();
                sent += size;
                host.send(order, size);
            }
            Arrival::Answer(order) => host.answer(order),
            Arrival::Fill(order, part) => host.fill(order, orders[order][part]),
            Arrival::Frame(order, part) => host.frame(orders[order][part]),
        }
        if host.counted() < sent - 1e-6 {
            let after = &arrivals[..=i];
            return Some(format!(
                "{direction:?} counts {} of {sent} after {after:?}",
                host.counted()
            ));
        }
    }
    if (host.counted() - sent).abs() > 1e-6 || !host.is_empty() {
        return Some(format!(
            "{direction:?} ends at {} of {sent}: {arrivals:?}",
            host.counted()
        ));
    }
    None
}

fn assert_counts_once(orders: &[Vec<f64>]) {
    for direction in DIRECTIONS {
        let mut failures = Vec::new();
        let mut played = 0;
        arrival_orders(&arrivals_of(orders), &mut Vec::new(), &mut |arrivals| {
            played += 1;
            failures.extend(play(direction, orders, arrivals));
        });
        assert!(
            played > 0 && failures.is_empty(),
            "{} of {played}: {:#?}",
            failures.len(),
            &failures[..failures.len().min(3)]
        );
    }
}

#[test]
fn an_order_counts_once_whatever_arrives_first() {
    assert_counts_once(&[vec![1.0]]);
    assert_counts_once(&[vec![0.4, 0.6]]);
    assert_counts_once(&[vec![0.2, 0.3, 0.5]]);
}

#[test]
fn two_quick_adds_each_count_once() {
    assert_counts_once(&[vec![1.0], vec![2.0]]);
    assert_counts_once(&[vec![1.0], vec![1.0]]);
}

/// More parts than the ledger enumerates, the fills and frames each a different way round.
#[test]
fn an_order_filled_in_many_parts_counts_once() {
    let orders = [vec![0.05; 20]];
    for direction in DIRECTIONS {
        for lag in [0_usize, 1, 7, 19] {
            for frames_first in [false, true] {
                let mut arrivals = vec![Arrival::Send(0)];
                for step in 0..20 + lag {
                    let (ahead, behind) = (step, step.checked_sub(lag));
                    let first = (ahead < 20).then_some(ahead);
                    let second = behind.filter(|part| *part < 20);
                    let (fill, frame) = if frames_first {
                        (second, first)
                    } else {
                        (first, second)
                    };
                    arrivals.extend(fill.map(|part| Arrival::Fill(0, part)));
                    arrivals.extend(frame.map(|part| Arrival::Frame(0, part)));
                    if step == 10 {
                        arrivals.push(Arrival::Answer(0));
                    }
                }
                assert_eq!(play(direction, &orders, &arrivals), None);
            }
        }
    }
}

/// A read for one add lands the other's fill while its answer is still to come, and another part follows.
#[test]
fn a_read_keeps_the_fills_an_answer_still_has_to_name() {
    for direction in DIRECTIONS {
        let mut host = Host::new(direction, 0.0);
        host.send(0, 1.0);
        host.send(1, 1.0);
        host.fill(1, 0.6);
        host.fill(0, 1.0);
        host.answer(0);
        host.read(1.6);
        host.fill(1, 0.4);
        host.frame(0.4);
        assert!(
            host.counted() > 2.0,
            "nothing names the second add's fills yet"
        );
        host.answer(1);
        assert!((host.counted() - 2.0).abs() < 1e-9, "{}", host.counted());
        assert!(host.is_empty());
    }
}

/// Only the exact venue id on its own side claims a fill, never its size, price or time.
#[test]
fn a_fill_under_another_id_is_never_claimed() {
    for direction in DIRECTIONS {
        let mut host = Host::new(direction, HELD);
        host.send(0, 1.0);
        host.fill(9, 1.0);
        host.answer(0);
        assert!((host.counted() - (HELD + 2.0)).abs() < 1e-9);
        host.frame(1.0);
        assert!(host.counted() >= HELD + 2.0 - 1e-9);
    }
}

/// An order that rests unfilled is judged from its first fill: another order's move before it is not its own, alone
/// or beside an add still in flight, which keeps its own start.
#[test]
fn an_order_that_rests_is_not_hidden_by_a_move_before_its_first_fill() {
    for direction in DIRECTIONS {
        for beside_an_add in [false, true] {
            let mut host = Host::new(direction, 0.0);
            host.send_as(0, 0.05, false);
            let mut whole = 0.05 + 0.05;
            if beside_an_add {
                host.send(1, 0.3);
                whole += 0.3;
            }
            host.answer(0);
            assert_eq!(host.state.journals.is_empty(), !beside_an_add);
            host.frame(0.05); // another device's, its fill unheard
            host.fill(0, 0.05);
            assert!((host.counted() - whole).abs() < 1e-9, "{}", host.counted());
            if beside_an_add {
                host.frame(0.3);
                host.fill(1, 0.3);
                host.answer(1);
                assert!(host.counted() >= whole - 1e-9);
            }
            host.frame(0.05);
            assert!((host.counted() - whole).abs() < 1e-9, "{}", host.counted());
            assert!(host.is_empty());
        }
    }
}
