//! TEAL-1150 on a host that reads the store alone: rows, fills and position frames in every order. Whatever the
//! order, the book never counts less than the venue may hold, and once all have arrived each lot counts once.

use safe_cex_algos::AlgoStore;
use safe_cex_engine::Fill;
use safe_cex_engine::model as engine;

use super::LandedFills;
use crate::cli_gate::read_store_book;
use crate::host::closed_trade::SidePosition;
use crate::port::tests::{engine_market, engine_order, engine_position};
use crate::port::{StoreExtras, read_trade};
use crate::settings::AccountPolicy;
use crate::types::{AutoStopOptions, AutoStopOrRefused, Book, PositionSide};

const SYMBOL: &str = "BTCUSDT";
const HELD: f64 = 5.0;

#[derive(Clone, Copy)]
struct Direction {
    name: &'static str,
    long: bool,
    hedged: bool,
}

const DIRECTIONS: [Direction; 4] = [
    Direction {
        name: "one-way long",
        long: true,
        hedged: false,
    },
    Direction {
        name: "one-way short",
        long: false,
        hedged: false,
    },
    Direction {
        name: "hedge long",
        long: true,
        hedged: true,
    },
    Direction {
        name: "hedge short",
        long: false,
        hedged: true,
    },
];

/// What reaches the store: the next part of an order on its row, as a fill, or in the position.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Arrival {
    Row(usize),
    Fill(usize),
    Frame(usize),
}

struct Entry {
    id: &'static str,
    price: f64,
    size: f64,
    parts: Vec<f64>,
}

struct Host {
    direction: Direction,
    store: AlgoStore,
    landed: LandedFills,
    clock: f64,
}

impl Host {
    fn new(direction: Direction, held: f64) -> Self {
        let mut store = AlgoStore {
            venue: "bybit".into(),
            ..AlgoStore::default()
        };
        store.markets.insert(SYMBOL.into(), engine_market(SYMBOL));
        store.tickers.insert(
            SYMBOL.into(),
            engine::Ticker {
                symbol: SYMBOL.into(),
                last: 60_000.0,
                ..engine::Ticker::default()
            },
        );
        store.balance = Some(engine::Balance {
            used: 0.0,
            free: 1e9,
            total: 1e9,
            upnl: 0.0,
        });
        store.loaded = Some(engine::Loaded {
            balance: true,
            orders: true,
            markets: true,
            tickers: true,
            positions: true,
            positions_complete: true,
            orders_stale: false,
            positions_stale: false,
        });
        let mut host = Host {
            direction,
            store,
            landed: LandedFills::default(),
            clock: 1_000.0,
        };
        host.hold(held);
        host.observe(&[]);
        host
    }

    fn side(&self) -> engine::OrderSide {
        if self.direction.long {
            engine::OrderSide::Buy
        } else {
            engine::OrderSide::Sell
        }
    }

    fn position(&self) -> f64 {
        self.store.positions.iter().map(|p| p.contracts).sum()
    }

    fn hold(&mut self, size: f64) {
        self.store.positions.clear();
        if size > 0.0 {
            let mut position = engine_position(SYMBOL, 60_000.0 * size);
            position.contracts = size;
            if !self.direction.long {
                position.side = engine::PositionSide::Short;
            }
            if self.direction.hedged {
                position.position_mode = Some(engine::PositionMode::Hedged);
            }
            self.store.positions.push(position);
        }
    }

    /// The order's row once `filled` of it shows; it leaves the list when done.
    fn row(&mut self, id: &str, price: f64, size: f64, filled: f64) {
        self.store.orders.retain(|row| row.id != id);
        if size - filled > 1e-9 {
            let mut row = engine_order(id, SYMBOL);
            row.side = self.side();
            row.price = price;
            row.amount = size;
            row.filled = filled;
            row.remaining = size - filled;
            self.store.orders.push(row);
        }
    }

    fn fill(&self, id: &str, price: f64, amount: f64) -> Fill {
        Fill {
            id: None,
            order_id: id.into(),
            symbol: SYMBOL.into(),
            side: self.side(),
            price,
            amount,
        }
    }

    fn observe(&mut self, fills: &[Fill]) -> bool {
        self.clock += 1.0;
        self.landed.observe(&self.store, fills, self.clock)
    }

    fn book_with(&self, landed: Option<&LandedFills>) -> Book {
        let trade = read_trade(&self.store, &StoreExtras::default(), SYMBOL).unwrap();
        let policy: AccountPolicy = serde_json::from_value(serde_json::json!({
            "kind": "enforced", "maxLoss": { "kind": "amount", "value": 10_000 }, "bufferBps": 0
        }))
        .unwrap();
        read_store_book(&trade, "main", policy, None, Vec::new(), landed, self.clock)
    }

    /// What the book says the side may hold: the position, the resting rows and what counts beside them.
    fn counted(&self) -> f64 {
        let rows: f64 = self.store.orders.iter().map(|row| row.remaining).sum();
        let beside: f64 = self
            .book_with(Some(&self.landed))
            .extra_entries
            .iter()
            .flatten()
            .map(|entry| entry.native_size)
            .sum();
        self.position() + rows + beside
    }

    fn stop(&self, landed: Option<&LandedFills>) -> f64 {
        let side = if self.direction.long {
            PositionSide::Long
        } else {
            PositionSide::Short
        };
        match crate::auto_stop_price(&self.book_with(landed), side, &AutoStopOptions::default()) {
            AutoStopOrRefused::Price(at) => at.price,
            other => panic!("no auto stop price: {other:?}"),
        }
    }
}

fn arrival_orders(entries: &[Entry]) -> Vec<Vec<Arrival>> {
    fn extend(
        left: &mut Vec<(Arrival, usize)>,
        so_far: &mut Vec<Arrival>,
        out: &mut Vec<Vec<Arrival>>,
    ) {
        if left.iter().all(|(_, count)| *count == 0) {
            out.push(so_far.clone());
            return;
        }
        for i in 0..left.len() {
            if left[i].1 == 0 {
                continue;
            }
            left[i].1 -= 1;
            so_far.push(left[i].0);
            extend(left, so_far, out);
            so_far.pop();
            left[i].1 += 1;
        }
    }
    let mut left: Vec<(Arrival, usize)> = entries
        .iter()
        .enumerate()
        .flat_map(|(i, entry)| {
            [Arrival::Row(i), Arrival::Fill(i), Arrival::Frame(i)]
                .map(|kind| (kind, entry.parts.len()))
        })
        .collect();
    let mut out = Vec::new();
    extend(&mut left, &mut Vec::new(), &mut out);
    out
}

/// Plays one arrival order; what went wrong, or `None`.
fn play(direction: Direction, entries: &[Entry], arrivals: &[Arrival]) -> Option<String> {
    let mut host = Host::new(direction, HELD);
    for entry in entries {
        host.row(entry.id, entry.price, entry.size, 0.0);
    }
    host.observe(&[]);
    let whole = HELD + entries.iter().map(|entry| entry.size).sum::<f64>();
    let mut seen: Vec<[usize; 3]> = vec![[0; 3]; entries.len()];
    for (step, arrival) in arrivals.iter().enumerate() {
        let (i, kind) = match *arrival {
            Arrival::Row(i) => (i, 0),
            Arrival::Fill(i) => (i, 1),
            Arrival::Frame(i) => (i, 2),
        };
        let entry = &entries[i];
        let part = entry.parts[seen[i][kind]];
        seen[i][kind] += 1;
        let mut fills = Vec::new();
        match arrival {
            Arrival::Row(_) => {
                let filled = entry.parts[..seen[i][0]].iter().sum();
                host.row(entry.id, entry.price, entry.size, filled);
            }
            Arrival::Fill(_) => fills.push(host.fill(entry.id, entry.price, part)),
            Arrival::Frame(_) => host.hold(host.position() + part),
        }
        host.observe(&fills);
        // a row gone before its fill and frame are heard says nothing: it may have been cancelled
        let unheard_gone = entries.iter().zip(&seen).any(|(entry, seen)| {
            let done = entry.size - entry.parts[..seen[0]].iter().sum::<f64>() <= 1e-9;
            done && seen[1] < entry.parts.len() && seen[2] < entry.parts.len()
        });
        if !unheard_gone && host.counted() < whole - 1e-6 {
            return Some(format!(
                "{}: counts {} of {whole} after {:?}",
                direction.name,
                host.counted(),
                &arrivals[..=step]
            ));
        }
    }
    let counted = host.counted();
    ((counted - whole).abs() > 1e-6).then(|| {
        format!(
            "{}: ends at {counted} of {whole}: {arrivals:?}",
            direction.name
        )
    })
}

fn entry(id: &'static str, price: f64, size: f64, parts: &[f64]) -> Entry {
    Entry {
        id,
        price,
        size,
        parts: parts.to_vec(),
    }
}

fn assert_counts_once(entries: &[Entry]) {
    let orders = arrival_orders(entries);
    let failures: Vec<String> = DIRECTIONS
        .iter()
        .flat_map(|direction| {
            orders
                .iter()
                .filter_map(|order| play(*direction, entries, order))
        })
        .collect();
    assert!(
        failures.is_empty(),
        "{} of {}: {:#?}",
        failures.len(),
        orders.len() * DIRECTIONS.len(),
        &failures[..failures.len().min(5)]
    );
}

#[test]
fn a_part_filled_entry_counts_once_whatever_arrives_first() {
    assert_counts_once(&[entry("a", 59_900.0, 1.0, &[0.4])]);
    assert_counts_once(&[entry("a", 59_900.0, 1.0, &[0.4, 0.3])]);
}

#[test]
fn an_entry_filled_to_the_end_counts_once_whatever_arrives_first() {
    assert_counts_once(&[entry("a", 59_900.0, 1.0, &[0.4, 0.6])]);
    assert_counts_once(&[entry("a", 59_900.0, 1.0, &[0.2, 0.3, 0.5])]);
}

#[test]
fn two_entries_filling_at_once_each_count_once() {
    assert_counts_once(&[
        entry("a", 59_900.0, 1.0, &[0.4]),
        entry("b", 59_800.0, 2.0, &[0.7]),
    ]);
    // the same size, so only the amounts add up, never whose they are
    assert_counts_once(&[
        entry("a", 59_900.0, 1.0, &[0.4]),
        entry("b", 59_800.0, 1.0, &[0.4]),
    ]);
}

/// The stop itself: beside the position only what it does not hold.
#[test]
fn the_double_count_no_longer_pulls_the_stop_nearer() {
    for direction in DIRECTIONS {
        let mut host = Host::new(direction, HELD);
        host.row("a", 60_000.0, 1.0, 0.0);
        host.observe(&[]);
        host.row("a", 60_000.0, 1.0, 0.4);
        let fill = host.fill("a", 60_000.0, 0.4);
        assert!(host.observe(&[fill]) || host.counted() > 6.0);
        host.hold(HELD + 0.4);
        assert!(host.observe(&[]), "what is proven changed");
        let distance = |stop: f64| (60_000.0 - stop).abs();
        let (once, twice) = (host.stop(Some(&host.landed)), host.stop(None));
        assert!(
            distance(once) > distance(twice),
            "{}: {once} against {twice}",
            direction.name
        );
        let mut fresh = Host::new(direction, HELD + 0.4);
        fresh.row("a", 60_000.0, 0.6, 0.0);
        fresh.observe(&[]);
        assert_eq!(once, fresh.stop(None), "{}", direction.name);
    }
}

/// A restarted host finds the row part filled: nothing says the position holds it until a read asked for later.
#[test]
fn a_row_first_seen_part_filled_counts_until_a_read_asked_for_after_it() {
    for direction in DIRECTIONS {
        let mut host = Host::new(direction, HELD);
        host.landed = LandedFills::default();
        host.row("a", 59_900.0, 1.0, 0.4);
        host.observe(&[]);
        assert!((host.counted() - (HELD + 1.0)).abs() < 1e-9);
        // a read asked for before the row was seen may be older than the fill
        host.store.positions_requested_at = Some(host.clock - 1.0);
        host.observe(&[]);
        assert!((host.counted() - (HELD + 1.0)).abs() < 1e-9);
        host.store.positions_requested_at = Some(host.clock);
        host.observe(&[]);
        assert!(
            (host.counted() - (HELD + 0.6)).abs() < 1e-9,
            "{}",
            direction.name
        );
    }
}

/// TEAL-1641: a row with its remaining size in coins beside contracts counts as the same row all in contracts,
/// while it rests and once it vanished.
#[test]
fn a_row_with_its_remaining_size_in_coins_counts_the_same_contracts() {
    for direction in DIRECTIONS {
        let beside = |coins: bool| {
            let mut host = Host::new(direction, HELD);
            host.landed = LandedFills::default();
            host.row("a", 59_900.0, 10.0, 4.0);
            if coins {
                let row = host.store.orders.last_mut().unwrap();
                row.remaining = 0.0001;
                row.extra = Some(engine::OrderExtra {
                    remaining_native: Some(6.0),
                    ..Default::default()
                });
            }
            let count = |host: &Host| -> f64 {
                let book = host.book_with(Some(&host.landed));
                let entries = book.extra_entries.iter().flatten();
                entries.map(|entry| entry.native_size).sum()
            };
            host.observe(&[]);
            let resting = count(&host);
            host.drop_stream();
            host.store.orders.clear();
            host.observe(&[]);
            [resting, count(&host)]
        };
        let plain = beside(false);
        assert!(plain[0] > 0.0 && plain[1] > plain[0], "{plain:?}");
        for (coins, plain) in beside(true).into_iter().zip(plain) {
            assert!(
                (coins - plain).abs() < 1e-9,
                "{}: {coins} {plain}",
                direction.name
            );
        }
    }
}

/// A read proves what showed before it was asked for, and nothing after.
#[test]
fn a_read_does_not_prove_a_later_fill() {
    let mut host = Host::new(DIRECTIONS[0], HELD);
    host.row("a", 59_900.0, 1.0, 0.4);
    host.observe(&[]);
    let asked = host.clock;
    host.row("a", 59_900.0, 1.0, 0.7);
    host.observe(&[]);
    host.store.positions_requested_at = Some(asked);
    host.hold(HELD + 0.4);
    host.observe(&[]);
    assert!(
        (host.counted() - (HELD + 1.0)).abs() < 1e-9,
        "{}",
        host.counted()
    );
    host.hold(HELD + 0.7);
    host.observe(&[]);
    assert!(
        (host.counted() - (HELD + 1.0)).abs() < 1e-9,
        "{}",
        host.counted()
    );
}

/// A close and a fill that cancel out look like nothing moved: neither is taken as landed.
#[test]
fn a_close_beside_the_fill_never_proves_it() {
    let mut host = Host::new(DIRECTIONS[0], HELD);
    host.row("a", 59_900.0, 1.0, 0.0);
    host.observe(&[]);
    host.row("a", 59_900.0, 1.0, 0.4);
    let mut close = host.fill("tp", 60_100.0, 0.4);
    close.side = engine::OrderSide::Sell;
    host.observe(&[close]);
    assert_eq!(host.landed.landed("a"), 0.0);
}

/// Fills missed while the feed was down could explain any move, so a move proves nothing until a read.
#[test]
fn a_move_after_missed_fills_proves_nothing() {
    let mut host = Host::new(DIRECTIONS[0], HELD);
    host.row("a", 59_900.0, 1.0, 0.0);
    host.observe(&[]);
    host.landed.missed_fills();
    host.row("a", 59_900.0, 1.0, 0.4);
    host.hold(HELD + 0.4);
    host.observe(&[]);
    assert_eq!(host.landed.landed("a"), 0.0);
    host.store.positions_requested_at = Some(host.clock);
    host.observe(&[]);
    assert!((host.landed.landed("a") - 0.4).abs() < 1e-9);
}

/// An unexplained move is not kept to explain a fill much later.
#[test]
fn an_old_unexplained_move_is_forgotten() {
    let mut host = Host::new(DIRECTIONS[0], HELD);
    host.row("a", 59_900.0, 1.0, 0.0);
    host.observe(&[]);
    host.hold(HELD + 0.4);
    host.observe(&[]);
    host.clock += super::UNMATCHED_MS + 1.0;
    host.observe(&[]);
    host.row("a", 59_900.0, 1.0, 0.4);
    host.observe(&[]);
    assert_eq!(host.landed.landed("a"), 0.0);
    host.hold(HELD + 0.8);
    host.observe(&[]);
    assert!((host.landed.landed("a") - 0.4).abs() < 1e-9);
}

/// A fill whose price is not known comes as 0 (TEAL-1440), which is never the worse price.
#[test]
fn a_fill_without_a_price_takes_the_next_one_known() {
    for direction in DIRECTIONS {
        let mut host = Host::new(direction, HELD);
        for price in [0.0, 59_000.0] {
            let fill = Fill {
                id: None,
                order_id: "a".into(),
                symbol: SYMBOL.into(),
                side: host.side(),
                price,
                amount: 0.2,
            };
            host.observe(&[fill]);
        }
        let heard = host.landed.heard_lots(SYMBOL);
        assert_eq!(heard.len(), 1, "{}", direction.name);
        assert_eq!(heard[0].price, 59_000.0, "{}", direction.name);
        assert!((heard[0].native_size - 0.4).abs() < 1e-9);
    }
}

/// A cancelled part-filled order's row may stay listed: its lots are not heard again.
#[test]
fn a_cancelled_row_that_stays_listed_counts_nothing_more() {
    let mut host = Host::new(DIRECTIONS[0], HELD);
    host.row("a", 59_900.0, 1.0, 0.4);
    host.hold(HELD + 0.4);
    host.observe(&[]);
    host.store.orders[0].status = engine::OrderStatus::Canceled;
    for _ in 0..3 {
        host.clock += super::UNMATCHED_MS;
        host.observe(&[]);
        assert!(host.landed.heard_lots(SYMBOL).is_empty());
    }
}

impl Host {
    fn low(&self) -> bool {
        let side = |long| {
            if long {
                PositionSide::Long
            } else {
                PositionSide::Short
            }
        };
        // an out-of-date list holds both sides of a one-way position
        assert!(
            self.landed.out_of_date()
                || !self
                    .landed
                    .count_may_be_low(SYMBOL, side(!self.direction.long))
        );
        self.landed
            .count_may_be_low(SYMBOL, side(self.direction.long))
    }

    /// Another device's order of the same size shows in the position, then ours is heard filling.
    fn misread(direction: Direction) -> Host {
        let mut host = Host::new(direction, HELD);
        host.row("a", 59_900.0, 1.0, 0.0);
        host.observe(&[]);
        host.hold(HELD + 1.0);
        host.observe(&[]);
        assert!(!host.low());
        host.row("a", 59_900.0, 1.0, 1.0);
        let fill = host.fill("a", 59_900.0, 1.0);
        assert!(host.observe(&[fill]));
        assert!(host.low(), "{}", direction.name);
        assert!((host.counted() - (HELD + 1.0)).abs() < 1e-9); // the exchange holds one more
        host
    }
}

/// An order from elsewhere shows before its own fill and ours is taken for it. No time ends that, only proof.
#[test]
fn a_count_that_may_be_low_stays_so_until_proof() {
    for direction in DIRECTIONS {
        let still_low = |host: &mut Host| {
            for _ in 0..5 {
                host.clock += 20_000.0;
                host.observe(&[]);
                assert!(host.low(), "{}", direction.name);
            }
        };
        let mut own_frame = Host::misread(direction);
        still_low(&mut own_frame);
        own_frame.hold(HELD + 2.0);
        assert!(own_frame.observe(&[]));
        assert!(!own_frame.low());

        let mut others_fill = Host::misread(direction);
        still_low(&mut others_fill);
        let fill = others_fill.fill("elsewhere", 59_900.0, 1.0);
        assert!(others_fill.observe(&[fill]));
        assert!(!others_fill.low());
        others_fill.hold(HELD + 2.0);
        others_fill.observe(&[]);
        assert!(!others_fill.low());

        let mut read = Host::misread(direction);
        let heard = read.clock;
        still_low(&mut read);
        read.store.positions_requested_at = Some(heard - 1.0);
        read.observe(&[]);
        assert!(read.low(), "asked for before the fill");
        read.store.positions_requested_at = Some(read.clock);
        assert!(read.observe(&[]));
        assert!(!read.low());

        let mut closed = Host::misread(direction);
        closed.hold(0.0);
        assert!(closed.observe(&[]));
        assert!(!closed.low());
    }
}

/// A fill whose position never comes stops counting after a while: that is no proof either.
#[test]
fn a_fill_no_position_ever_shows_leaves_the_count_low() {
    for direction in DIRECTIONS {
        let mut host = Host::new(direction, HELD);
        let fill = host.fill("market", 60_000.0, 0.4);
        host.observe(&[fill]);
        assert!(!host.low(), "it counts beside the position");
        host.clock += super::UNMATCHED_MS + 1.0;
        host.observe(&[]);
        assert!(host.landed.heard_lots(SYMBOL).is_empty());
        assert!(host.low(), "{}", direction.name);
        host.hold(HELD + 0.4);
        host.observe(&[]);
        assert!(!host.low());
    }
}

#[test]
fn asks_the_exchange_only_while_the_count_may_be_low_and_less_and_less_often() {
    let mut usual = Host::new(DIRECTIONS[0], HELD);
    usual.row("a", 59_900.0, 1.0, 0.0);
    usual.observe(&[]);
    usual.row("a", 59_900.0, 1.0, 0.4);
    let fill = usual.fill("a", 59_900.0, 0.4);
    usual.observe(&[fill]);
    usual.hold(HELD + 0.4);
    usual.observe(&[]);
    assert_eq!(usual.landed.ask_due(), None);

    let mut host = Host::misread(DIRECTIONS[0]);
    let mut at = host.clock;
    for wait in [
        1_500.0, 3_000.0, 6_000.0, 15_000.0, 30_000.0, 60_000.0, 60_000.0,
    ] {
        assert_eq!(host.landed.ask_due(), Some(at + wait));
        assert!(!host.landed.take_ask(at + wait - 1.0));
        at += wait;
        assert!(host.landed.take_ask(at));
    }
    host.hold(HELD + 2.0);
    host.observe(&[]);
    assert_eq!(host.landed.ask_due(), None);
}

/// A take profit or a stop whose position shows before its fill hides nothing the stop must cover.
#[test]
fn a_close_whose_position_beats_its_fill_holds_nothing() {
    for direction in DIRECTIONS {
        for size in [2.0, HELD] {
            let mut host = Host::new(direction, HELD);
            host.hold(HELD - size);
            host.observe(&[]);
            let mut fill = host.fill("tp", 60_100.0, size);
            fill.side = if direction.long {
                engine::OrderSide::Sell
            } else {
                engine::OrderSide::Buy
            };
            host.observe(&[fill]);
            let side = if direction.long {
                PositionSide::Long
            } else {
                PositionSide::Short
            };
            for _ in 0..2 {
                assert!(
                    !host.landed.count_may_be_low(SYMBOL, side),
                    "{}",
                    direction.name
                );
                assert_eq!(host.landed.ask_due(), None, "{}", direction.name);
                host.clock += super::UNMATCHED_MS + 1.0;
                host.observe(&[]);
            }
        }
    }
}

impl Host {
    /// The private stream dropped: rows and `positions_complete` stay as they were (TEAL-1099).
    fn drop_stream(&mut self) {
        self.stale(true);
        self.observe(&[]);
    }

    fn stale(&mut self, stale: bool) {
        self.store.loaded.as_mut().unwrap().positions_stale = stale;
    }

    /// The list read after the drop: asked for just now, and current.
    fn list_again(&mut self, held: f64) {
        self.store.positions_requested_at = Some(self.clock);
        self.hold(held);
        self.stale(false);
        self.observe(&[]);
    }

    fn assert_counts(&self, expected: f64, when: &str) {
        let counted = self.counted();
        assert!(
            (counted - expected).abs() < 1e-9,
            "{}, {when}: counts {counted} of {expected}",
            self.direction.name
        );
    }
}

/// TEAL-1099: an order that filled keeps counting beside an old position until a current list settles it, however
/// long that takes. Heard just before the drop or just after.
#[test]
fn an_out_of_date_position_settles_no_order_that_left() {
    for direction in DIRECTIONS {
        for heard_first in [true, false] {
            let mut host = Host::new(direction, HELD);
            host.row("a", 59_900.0, 1.0, 0.0);
            host.observe(&[]);
            if !heard_first {
                host.drop_stream();
            }
            host.row("a", 59_900.0, 1.0, 1.0);
            let fill = host.fill("a", 59_900.0, 1.0);
            host.observe(&[fill]);
            host.stale(true);
            for _ in 0..5 {
                host.clock += 20_000.0;
                host.observe(&[]);
                host.assert_counts(HELD + 1.0, "out of date");
            }
            host.list_again(HELD + 1.0);
            host.assert_counts(HELD + 1.0, "current");
            assert!(!host.low() && host.landed.heard_lots(SYMBOL).is_empty());
        }
    }
}

/// TEAL-1099: flat on an old list, with a position opened since. A row that shows before the next list may be from a
/// fill that was missed, so it proves nothing of the order heard.
#[test]
fn an_out_of_date_flat_list_is_no_known_start() {
    for direction in DIRECTIONS {
        let mut host = Host::new(direction, 0.0);
        host.row("a", 59_900.0, 1.0, 0.0);
        host.observe(&[]);
        host.drop_stream();
        host.row("a", 59_900.0, 1.0, 0.4);
        let fill = host.fill("a", 59_900.0, 0.4);
        host.observe(&[fill]);
        host.hold(0.4);
        host.observe(&[]);
        host.assert_counts(1.4, "out of date");
        host.clock += 20_000.0;
        host.observe(&[]);
        host.assert_counts(1.4, "out of date for long");
        // the list holds the missed fill and ours
        host.list_again(0.8);
        host.assert_counts(1.4, "current");
        assert!((host.landed.landed("a") - 0.4).abs() < 1e-9);
    }
}

/// TEAL-1099: the jump from an old position to the next list holds whatever was missed. It is matched to no fill that
/// showed after that list was asked for.
#[test]
fn the_first_list_after_a_drop_proves_only_what_showed_before_it_was_asked_for() {
    for direction in DIRECTIONS {
        for held in [0.0, HELD] {
            let mut host = Host::new(direction, held);
            host.row("a", 59_900.0, 1.0, 0.0);
            host.observe(&[]);
            host.drop_stream();
            host.clock += 20_000.0;
            host.store.positions_requested_at = Some(host.clock);
            host.row("a", 59_900.0, 1.0, 0.4);
            let fill = host.fill("a", 59_900.0, 0.4);
            host.observe(&[fill]);
            // another order's fill was missed
            host.hold(held + 0.4);
            host.stale(false);
            host.observe(&[]);
            assert_eq!(host.landed.landed("a"), 0.0, "{} {held}", direction.name);
            host.assert_counts(held + 1.4, "current");
            // our own position update
            host.hold(held + 0.8);
            host.observe(&[]);
            host.assert_counts(held + 1.4, "ours shown");
        }
    }
}

/// TEAL-1099: what a move proved before the drop stays proven, and a count that may be low stays so through it.
#[test]
fn an_out_of_date_list_takes_nothing_back_and_ends_no_doubt() {
    for direction in DIRECTIONS {
        let mut host = Host::new(direction, HELD);
        host.row("a", 59_900.0, 1.0, 0.4);
        host.hold(HELD + 0.4);
        host.observe(&[]);
        host.drop_stream();
        host.clock += 20_000.0;
        host.observe(&[]);
        host.assert_counts(HELD + 1.0, "proven before");

        let mut doubt = Host::misread(direction);
        doubt.drop_stream();
        doubt.hold(HELD + 2.0);
        doubt.observe(&[]);
        assert!(doubt.low(), "a move on an old list may be a missed fill's");
        doubt.hold(0.0);
        doubt.observe(&[]);
        assert!(doubt.low(), "nor does it show a close");
        doubt.list_again(HELD + 2.0);
        assert!(!doubt.low());
    }
}

/// How an order leaves the list while the positions list is out of date.
#[derive(Clone, Copy, Debug)]
enum Leaves {
    Cancelled { unfilled: bool },
    FilledOut,
}

/// TEAL-1099: whatever leaves the list while the positions are out of date, all of it keeps counting and the stop may
/// not move farther, until a current list settles both. A row that reads cancelled does not say what filled: a venue's
/// answer to a cancel can mark it so. After an undated list the hold may last until the next dated read. The first fill was matched to nothing in 15 s, so while its order rested it still counted.
#[test]
fn an_order_that_leaves_on_an_out_of_date_list_loosens_nothing() {
    let leaves = [
        Leaves::Cancelled { unfilled: true },
        Leaves::Cancelled { unfilled: false },
        Leaves::FilledOut,
    ];
    for direction in DIRECTIONS {
        for leave in leaves {
            for dated in [true, false] {
                let case = format!("{} {leave:?}, dated {dated}", direction.name);
                let filled = if matches!(leave, Leaves::Cancelled { unfilled: true }) {
                    0.0
                } else {
                    1.0
                };
                let mut host = Host::new(direction, HELD);
                host.row("a", 59_900.0, 2.0, filled);
                let fill = (filled > 0.0).then(|| host.fill("a", 59_900.0, filled));
                host.observe(fill.as_slice());
                host.clock += 20_000.0;
                host.observe(&[]);
                host.assert_counts(HELD + 2.0, &case);
                assert!(!host.low(), "{case}");
                host.drop_stream();

                let whole = if matches!(leave, Leaves::FilledOut) {
                    host.row("a", 59_900.0, 2.0, 2.0);
                    let rest = host.fill("a", 59_900.0, 1.0);
                    host.observe(&[rest]);
                    2.0
                } else {
                    host.store.orders[0].status = engine::OrderStatus::Canceled;
                    host.observe(&[]);
                    filled
                };
                for _ in 0..5 {
                    let rows: f64 = host.store.orders.iter().map(|row| row.remaining).sum();
                    // `counted` adds the rows' remaining, which a cancelled row no longer rests with
                    host.assert_counts(HELD + 2.0 + rows, &case);
                    assert!(host.low(), "{case}");
                    host.clock += 20_000.0;
                    host.observe(&[]);
                }

                if dated {
                    host.store.positions_requested_at = Some(host.clock);
                }
                host.hold(HELD + whole);
                host.stale(false);
                host.store.orders.clear();
                assert!(host.observe(&[]), "{case}: the stop may move again");
                host.assert_counts(HELD + whole, &case);
                if !dated && host.low() {
                    // an undated list does not say what it holds, so the exchange is asked for one that does
                    assert!(host.landed.ask_due().is_some(), "{case}");
                    host.store.positions_requested_at = Some(host.clock);
                    host.observe(&[]);
                    host.assert_counts(HELD + whole, &case);
                }
                assert!(!host.low(), "{case}");
            }
        }
    }
}

/// TEAL-1099: a list that is current but undated, and does not hold what the order filled, proves nothing of it: the
/// order stops counting, so the stop stays held.
#[test]
fn a_current_list_without_a_fill_keeps_the_hold() {
    for direction in DIRECTIONS {
        let mut host = Host::new(direction, HELD);
        host.row("a", 59_900.0, 1.0, 0.0);
        host.observe(&[]);
        host.drop_stream();
        host.row("a", 59_900.0, 1.0, 1.0);
        let fill = host.fill("a", 59_900.0, 1.0);
        host.observe(&[fill]);
        host.stale(false);
        host.observe(&[]);
        assert!(
            host.low() || host.counted() > HELD + 0.9,
            "{}",
            direction.name
        );
        host.hold(HELD + 1.0);
        host.observe(&[]);
        assert!(!host.low(), "{}", direction.name);
        host.assert_counts(HELD + 1.0, "shown");
    }
}

/// TEAL-1099: an order that just vanishes while the positions are out of date may have filled unheard. Its unfilled
/// part keeps counting until the first current list, so the stop after an add is priced as if it still rested.
#[test]
fn an_order_that_vanishes_keeps_its_unfilled_part_until_a_current_list() {
    for direction in DIRECTIONS {
        for add_heard in [true, false] {
            for (dated, filled_unheard) in
                [(true, true), (true, false), (false, true), (false, false)]
            {
                let case = format!("add heard {add_heard}, dated {dated}, filled {filled_unheard}");
                let mut rests = Host::new(direction, HELD);
                let mut gone = Host::new(direction, HELD);
                for host in [&mut rests, &mut gone] {
                    host.row("a", 59_900.0, 2.0, 0.0);
                    host.observe(&[]);
                    host.drop_stream();
                }
                gone.store.orders.clear();
                gone.observe(&[]);
                gone.assert_counts(HELD + 2.0, &case);
                for host in [&mut rests, &mut gone] {
                    if add_heard {
                        let add = host.fill("add", 60_000.0, 1.0);
                        host.observe(&[add]);
                    } else {
                        host.hold(HELD + 1.0);
                        host.observe(&[]);
                    }
                }
                for _ in 0..3 {
                    gone.assert_counts(HELD + 2.0 + 1.0, &case);
                    assert_eq!(
                        gone.stop(Some(&gone.landed)),
                        rests.stop(Some(&rests.landed)),
                        "{}, {case}",
                        direction.name
                    );
                    gone.clock += 20_000.0;
                    gone.observe(&[]);
                }

                if dated {
                    gone.store.positions_requested_at = Some(gone.clock);
                }
                let held = HELD + 1.0 + if filled_unheard { 2.0 } else { 0.0 };
                gone.hold(held);
                gone.stale(false);
                assert!(gone.observe(&[]), "{case}: the stop may move again");
                gone.assert_counts(held, &case);
            }
        }
    }
}

/// TEAL-1099: what is heard of an order that vanished takes the place of as much of its unfilled part, a row that comes
/// back or was amended under its client id speaks for itself, and an account reset ends nothing.
#[test]
fn an_order_that_vanished_counts_once_whatever_comes_of_it() {
    for direction in DIRECTIONS {
        let vanished = || {
            let mut host = Host::new(direction, HELD);
            host.row("a", 59_900.0, 2.0, 0.5);
            host.store.orders[0].client_order_id = Some("mine".into());
            let fill = host.fill("a", 59_900.0, 0.5);
            host.hold(HELD + 0.5);
            host.observe(&[fill]);
            host.assert_counts(HELD + 2.0, "rests");
            host.drop_stream();
            let row = host.store.orders.remove(0);
            host.observe(&[]);
            host.assert_counts(HELD + 2.0, "vanished");
            (host, row)
        };
        let (mut heard, _) = vanished();
        for _ in 0..3 {
            let fill = heard.fill("a", 59_900.0, 0.5);
            heard.observe(&[fill]);
            heard.assert_counts(HELD + 2.0, "heard");
        }

        let (mut back, row) = vanished();
        back.store.orders.push(row.clone());
        back.observe(&[]);
        back.assert_counts(HELD + 2.0, "back");

        let (mut amended, mut row) = vanished();
        row.id = "b".into();
        row.filled = 0.0;
        amended.store.orders.push(row);
        amended.observe(&[]);
        amended.assert_counts(HELD + 2.0, "amended");

        let (mut reset, _) = vanished();
        let loaded = reset.store.loaded;
        reset.store.loaded = Some(engine::Loaded::default());
        reset.observe(&[]);
        reset.store.loaded = loaded;
        reset.observe(&[]);
        reset.assert_counts(HELD + 2.0, "reset");
        reset.list_again(HELD + 0.5);
        reset.assert_counts(HELD + 0.5, "listed again");
    }
}

impl Host {
    /// The next lists are current but never marked complete: a missing row says nothing.
    fn list_incomplete(&mut self) {
        self.store.loaded.as_mut().unwrap().positions_complete = false;
        self.stale(false);
    }

    /// An order of 2, `filled` of it held, whose row goes while the positions are out of date.
    fn vanished(direction: Direction, held: f64, filled: f64) -> Host {
        let mut host = Host::new(direction, held);
        host.row("a", 59_900.0, 2.0, filled);
        if filled > 0.0 {
            let fill = host.fill("a", 59_900.0, filled);
            host.observe(&[fill]);
            host.hold(held + filled);
        }
        host.observe(&[]);
        host.drop_stream();
        host.store.orders.clear();
        host.observe(&[]);
        host
    }
}

/// TEAL-1099: the order's own row in a current list proves its leg, whatever the other side of a hedged account shows.
#[test]
fn a_vanished_order_ends_with_its_own_leg_on_an_incomplete_list() {
    for direction in DIRECTIONS {
        for filled in [0.0, 0.5] {
            let mut host = Host::vanished(direction, HELD, filled);
            host.assert_counts(HELD + 2.0, "vanished");
            // well past the 15 s a filled order is remembered for, before and after the list
            host.clock += 40_000.0;
            host.observe(&[]);
            host.assert_counts(HELD + 2.0, "out of date");
            host.list_incomplete();
            for _ in 0..4 {
                host.observe(&[]);
                host.assert_counts(HELD + filled, "current");
                // the other side of a hedged account is not listed: only that one is still held
                let side = if direction.long {
                    PositionSide::Long
                } else {
                    PositionSide::Short
                };
                assert!(
                    !host.landed.count_may_be_low(SYMBOL, side),
                    "{}",
                    direction.name
                );
                assert_eq!(host.landed.ask_due(), None, "{}", direction.name);
                host.clock += 20_000.0;
            }
        }
    }
}

/// TEAL-1099: with no row of its own on an incomplete list, an order that vanished counts on, its filled part once, and
/// the exchange is asked. Only a read asked for since the list was current says the side is flat.
#[test]
fn a_vanished_order_whose_side_is_not_listed_waits_for_a_read() {
    for direction in DIRECTIONS {
        for (held, filled) in [(HELD, 0.0), (HELD, 0.5), (0.0, 0.0), (0.0, 0.5)] {
            let case = format!("{}, held {held}, filled {filled}", direction.name);
            let mut host = Host::vanished(direction, held, filled);
            let before = host.clock;
            host.hold(0.0);
            host.list_incomplete();
            let mut asked = 0;
            for _ in 0..5 {
                host.observe(&[]);
                host.assert_counts(2.0 - filled, &case);
                assert!(host.landed.ask_due().is_some(), "{case}: asks");
                asked += usize::from(host.landed.take_ask(host.clock));
                host.clock += 20_000.0;
            }
            assert!(asked >= 3, "{case}: asks again");

            host.landed.note_read(before, &|_, _| SidePosition::Flat);
            host.observe(&[]);
            host.assert_counts(2.0 - filled, &case);
            for answer in [SidePosition::Unlisted, SidePosition::Open] {
                host.landed.note_read(host.clock, &|_, _| answer);
                host.observe(&[]);
                host.assert_counts(2.0 - filled, &case);
            }
            host.landed
                .note_read(host.clock, &|_, _| SidePosition::Flat);
            host.observe(&[]);
            host.assert_counts(0.0, &case);
            assert_eq!(host.landed.ask_due(), None, "{case}");

            // or its row shows
            let mut shown = Host::vanished(direction, held, filled);
            shown.hold(0.0);
            shown.list_incomplete();
            shown.observe(&[]);
            shown.hold(1.0);
            shown.observe(&[]);
            shown.assert_counts(1.0, &case);
        }
    }
}

impl Host {
    /// The next lists are current and miss only a position on each market of `names` (TEAL-1258).
    fn list_missing(&mut self, names: &[&str]) {
        self.store.positions_except = names.iter().map(|name| (*name).into()).collect();
        self.list_incomplete();
    }
}

/// TEAL-1258: with a position on an unlisted market the list is never complete. It still says this market was flat
/// before its first entry, so that entry's filled part counts once. A list that misses this market says nothing.
#[test]
fn an_unlisted_position_leaves_the_other_markets_flat_after_a_load() {
    for direction in DIRECTIONS {
        for (names, counts) in [
            (&["NEW-PERP"][..], 1.0),
            (&["NEW-PERP", SYMBOL], 1.4),
            (&[], 1.4),
        ] {
            let mut host = Host::new(direction, 0.0);
            host.landed = LandedFills::default();
            host.list_missing(names);
            host.observe(&[]);
            host.row("a", 59_900.0, 1.0, 0.4);
            host.hold(0.4);
            let fill = host.fill("a", 59_900.0, 0.4);
            host.observe(&[fill]);
            host.assert_counts(counts, &format!("missing {names:?}"));
        }
    }
}

/// TEAL-1258: after a reconnect that list proves the vanished order's side flat, with no read of the exchange.
#[test]
fn an_unlisted_position_leaves_the_other_markets_proven_after_a_reconnect() {
    for direction in DIRECTIONS {
        for (held, filled) in [(HELD, 0.0), (HELD, 0.5), (0.0, 0.0), (0.0, 0.5)] {
            for (names, proven) in [(&["NEW-PERP"][..], true), (&["NEW-PERP", SYMBOL], false)] {
                let case = format!("missing {names:?}, held {held}, filled {filled}");
                let mut host = Host::vanished(direction, held, filled);
                host.hold(0.0);
                host.list_missing(names);
                host.clock += 40_000.0;
                host.observe(&[]);
                host.assert_counts(if proven { 0.0 } else { 2.0 - filled }, &case);
                assert_eq!(host.landed.ask_due().is_none(), proven, "{case}");
                // the next list covers it, with no row changed
                assert!(!host.landed.list_moved(&host.store), "{case}");
                host.list_missing(&["NEW-PERP"]);
                assert_eq!(host.landed.list_moved(&host.store), !proven, "{case}");
                host.observe(&[]);
                host.assert_counts(0.0, &case);
            }
        }
    }
}

/// A venue whose fills come in coins, on an inverse market of 100 USD a contract (TEAL-1448).
impl Host {
    fn inverse(venue: &str, direction: Direction) -> Host {
        let mut host = Host::new(direction, 0.0);
        host.store.venue = venue.into();
        let market = host.store.markets.get_mut(SYMBOL).unwrap();
        market.is_inverse = Some(true);
        market.contract_size = Some(100.0);
        host.store.tickers.clear();
        host.landed = LandedFills::default();
        host.hold_contracts(HELD);
        host.observe(&[]);
        host
    }

    fn hold_contracts(&mut self, contracts: f64) {
        self.hold(contracts);
        self.store.positions[0].notional = contracts * 100.0;
    }

    fn prices(&mut self, mark: f64, last: f64) {
        let ticker = engine::Ticker {
            symbol: SYMBOL.into(),
            mark,
            last,
            ..engine::Ticker::default()
        };
        self.store.tickers.insert(SYMBOL.into(), ticker);
    }

    /// The coins `contracts` are worth at `price`, filled with no price stated.
    fn unpriced(&self, contracts: f64, price: f64) -> Fill {
        self.fill("a", 0.0, contracts * 100.0 / price)
    }

    fn heard(&self) -> Vec<(f64, f64)> {
        let lots = self.landed.heard_lots(SYMBOL);
        let shown = |size: f64| (size * 1e6).round() / 1e6;
        lots.iter()
            .map(|lot| (lot.price, shown(lot.native_size)))
            .collect()
    }

    fn unread(&self) -> bool {
        let side = if self.direction.long {
            PositionSide::Long
        } else {
            PositionSide::Short
        };
        self.landed.count_may_be_low(SYMBOL, side)
    }

    /// A positions read asked for now, which finds `contracts`.
    fn read_contracts(&mut self, contracts: f64) {
        self.hold_contracts(contracts);
        self.store.positions_requested_at = Some(self.clock);
        self.observe(&[]);
    }
}

const COIN_FILLS: [&str; 4] = ["okx", "kucoin", "blofin", "mexc"];

#[test]
fn an_inverse_fill_without_a_price_keeps_its_size_until_the_position_is_read() {
    for venue in COIN_FILLS {
        for direction in DIRECTIONS {
            let when = format!("{venue} {}", direction.name);
            let mut host = Host::inverse(venue, direction);
            host.row("a", 60_000.0, 10.0, 0.0);
            host.prices(50_000.0, 40_000.0);
            host.observe(&[]);
            assert!(!host.unread(), "{when}");
            // the row leaves with its fill: its own price still sizes it, and prices nothing
            host.row("a", 60_000.0, 10.0, 10.0);
            let fill = host.unpriced(10.0, 60_000.0);
            host.observe(&[fill]);
            assert_eq!(host.heard(), [(0.0, 10.0)], "{when}");
            assert!(host.unread(), "{when}: a size by a stand-in is not certain");
            assert_eq!(host.landed.ask_due(), Some(host.clock + 1_500.0));
            // a position that moved by something else does not settle it, a read does
            host.hold_contracts(HELD + 9.0);
            host.observe(&[]);
            assert!(host.unread(), "{when}");
            host.read_contracts(HELD + 10.0);
            assert!(host.heard().is_empty(), "{when}");
            assert!(!host.unread(), "{when}");
            assert_eq!(host.landed.ask_due(), None, "{when}");
        }
    }
}

#[test]
fn a_stand_in_price_is_the_rows_then_the_mark_then_the_last() {
    for venue in COIN_FILLS {
        for (row, mark, last, by) in [
            (Some(60_000.0), 50_000.0, 40_000.0, 60_000.0),
            (Some(0.0), 50_000.0, 40_000.0, 50_000.0),
            (None, 50_000.0, 40_000.0, 50_000.0),
            (None, 0.0, 40_000.0, 40_000.0),
        ] {
            let mut host = Host::inverse(venue, DIRECTIONS[0]);
            host.prices(mark, last);
            if let Some(price) = row {
                host.row("a", price, 10.0, 0.0);
                host.observe(&[]);
                host.row("a", price, 10.0, 10.0);
            }
            let fill = host.unpriced(10.0, by);
            host.observe(&[fill]);
            assert_eq!(host.heard(), [(0.0, 10.0)], "{venue} {row:?} {mark} {last}");
        }
    }
}

#[test]
fn an_inverse_fill_no_price_can_size_has_the_position_read_at_once() {
    for venue in COIN_FILLS {
        for direction in DIRECTIONS {
            let when = format!("{venue} {}", direction.name);
            let mut host = Host::inverse(venue, direction);
            let fill = host.unpriced(10.0, 60_000.0);
            assert!(host.observe(&[fill]), "{when}");
            assert!(host.heard().is_empty() && host.unread(), "{when}");
            assert_eq!(host.landed.ask_due(), Some(host.clock), "{when}");
            assert!(host.landed.take_ask(host.clock));
            // no fill after it brings the next one forward
            let fill = host.unpriced(1.0, 60_000.0);
            host.observe(&[fill]);
            assert_eq!(host.landed.ask_due(), Some(host.clock - 1.0 + 3_000.0));
            // a read asked for before the fill proves nothing about it
            host.store.positions_requested_at = Some(host.clock - 1.0);
            host.observe(&[]);
            assert!(host.unread(), "{when}");
            host.read_contracts(HELD + 11.0);
            assert!(!host.unread(), "{when}");
            assert_eq!(host.landed.ask_due(), None, "{when}");
        }
    }
}

/// Only an inverse market needs a price to size a fill.
#[test]
fn a_linear_fill_without_a_price_is_sized_exactly() {
    for venue in ["okx", "kucoin", "blofin", "mexc", "bybit"] {
        let mut host = Host::new(DIRECTIONS[0], HELD);
        host.store.venue = venue.into();
        host.store.tickers.clear();
        let fill = host.fill("a", 0.0, 0.4);
        host.observe(&[fill]);
        assert_eq!(host.heard(), [(0.0, 0.4)], "{venue}");
        assert!(!host.unread(), "{venue}");
    }
}

/// The row's own count replaces a stand-in's once the position was read, so the next fill counts in full.
#[test]
fn a_stand_in_leaves_nothing_behind_once_the_position_is_read() {
    let mut host = Host::inverse("okx", DIRECTIONS[0]);
    host.row("a", 60_000.0, 20.0, 0.0);
    host.observe(&[]);
    // sized at 60,000 it reads 10.4 contracts, and the row says 10
    let fill = host.unpriced(10.4, 60_000.0);
    host.row("a", 60_000.0, 20.0, 10.0);
    host.observe(&[fill]);
    host.read_contracts(HELD + 10.0);
    assert!((host.landed.landed("a") - 10.0).abs() < 1e-9);
    host.row("a", 60_000.0, 20.0, 20.0);
    let fill = host.fill("a", 60_000.0, 10.0 * 100.0 / 60_000.0);
    host.observe(&[fill]);
    assert_eq!(host.heard(), [(60_000.0, 10.0)]);
}

/// Another order's update may show first. Only an answer asked for after the fill settles its size, and a store that
/// dates no read takes it from the host (`note_read`).
#[test]
fn only_an_answer_asked_for_after_the_fill_confirms_it_where_no_read_is_dated() {
    for direction in DIRECTIONS {
        for sized in [true, false] {
            let when = format!("{} {sized}", direction.name);
            let mut host = Host::inverse("okx", direction);
            if sized {
                host.prices(60_000.0, 0.0);
            }
            let fill = host.unpriced(10.0, 60_000.0);
            host.observe(&[fill]);
            let heard = host.clock;
            host.hold_contracts(HELD + 3.0);
            host.observe(&[]);
            assert!(host.unread(), "{when}: another order's update");
            for (asked, answer) in [
                (heard - 1.0, SidePosition::Open),
                (heard + 1.0, SidePosition::Unlisted),
            ] {
                host.landed.note_read(asked, &|_, _| answer);
                host.observe(&[]);
                assert!(host.unread(), "{when}");
            }
            host.hold_contracts(HELD + 13.0);
            host.landed.note_read(heard, &|_, _| SidePosition::Open);
            host.observe(&[]);
            assert!(!host.unread() && host.heard().is_empty(), "{when}");
        }
    }
}

#[test]
fn a_fill_nothing_sizes_is_asked_for_at_once_whatever_an_earlier_read_waits_for() {
    for direction in DIRECTIONS {
        let mut host = Host::inverse("okx", direction);
        host.prices(60_000.0, 0.0);
        let fill = host.unpriced(1.0, 60_000.0);
        host.observe(&[fill]);
        for _ in 0..5 {
            let due = host.landed.ask_due().unwrap();
            assert!(host.landed.take_ask(due));
        }
        assert!(host.landed.ask_due().unwrap() > host.clock + 30_000.0);
        host.store.tickers.clear();
        let fill = host.unpriced(1.0, 60_000.0);
        host.observe(&[fill]);
        assert_eq!(
            host.landed.ask_due(),
            Some(host.clock),
            "{}",
            direction.name
        );
    }
}
