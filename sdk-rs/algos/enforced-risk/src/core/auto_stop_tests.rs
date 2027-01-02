//! TEAL-693: an opening is priced with the stops the host never moves where they rest. Every
//! price is checked against `walked_loss`, a plain price walk written here, never the core's
//! `model_trade`.

use std::rc::Rc;

use super::{auto_stop_book, auto_stop_opening};
use crate::host::fixtures;
use crate::settings::{AccountPolicy, EnforcedPolicy, MaxLoss};
use crate::types::{
    AutoStopOpening, AutoStopOpeningOptions, AutoStopOptions, Book, BracketEntry, HostFn, Leg,
    Order, OrderSide, OrderStatus, OrderType, Position, PositionExtra, PositionMode, PositionSide,
    WorkingEntry,
};

const MAX_LOSS: f64 = 100.0;
const TICK: f64 = 0.1;
const SIZE: f64 = 0.01;

/// A long of `SIZE` at 60,000 (or flat), no fee and no buffer, so a loss is only price moves.
fn book(open: bool, orders: Vec<Order>) -> Book {
    let mut book = fixtures::book(
        &orders.into_iter().map(Rc::new).collect::<Vec<_>>(),
        MaxLoss::Amount { value: MAX_LOSS },
    );
    book.ctx.market.taker_fee = Some(0.0);
    book.policy = AccountPolicy::Enforced(EnforcedPolicy {
        max_loss: MaxLoss::Amount { value: MAX_LOSS },
        buffer_bps: 0.0,
        min_stop_distance_percent: None,
    });
    if open {
        book.positions = vec![Position {
            symbol: fixtures::SYMBOL.into(),
            side: PositionSide::Long,
            entry_price: 60_000.0,
            notional: Some(SIZE * 60_000.0),
            contracts: SIZE,
            position_mode: Some(PositionMode::OneWay),
            extra: Some(PositionExtra {
                contracts_native: Some(SIZE),
            }),
        }];
    }
    book.lot_step = Some(0.001);
    book.attached_stop_on_resting = true;
    book
}

fn order(id: &str, order_type: OrderType, side: OrderSide, price: f64) -> Order {
    Order {
        id: id.into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: fixtures::SYMBOL.into(),
        order_type,
        side,
        price,
        amount: SIZE,
        filled: 0.0,
        remaining: SIZE,
        reduce_only: false,
        close: None,
        client_order_id: None,
        last_update: 0.0,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}

/// The trader's own sized stop on the long: untagged, so the host never moves it.
fn traders_stop(price: f64) -> Order {
    Order {
        reduce_only: true,
        ..order("theirs", OrderType::StopLoss, OrderSide::Sell, price)
    }
}

/// A market buy of `SIZE` at the reference.
fn add() -> Vec<Leg> {
    vec![Leg {
        price: 60_000.0,
        native_size: SIZE,
        market_filled: true,
        trigger: None,
    }]
}

/// The host's ownership as it passes it: only tagged stops are auto stop loss's.
fn host_owned() -> AutoStopOpeningOptions {
    AutoStopOpeningOptions {
        owns_stop: Some(HostFn(Rc::new(|order: &Order| {
            order.client_order_id.is_some()
        }))),
        owns_entry_bracket: Some(HostFn(Rc::new(|entry: BracketEntry<'_>| match entry {
            BracketEntry::Order(order) => order.id != "theirs-entry",
            BracketEntry::Entry(_) => true,
        }))),
        ..AutoStopOpeningOptions::default()
    }
}

enum Event {
    Fill { price: f64, size: f64 },
    Stop { price: f64, size: f64 },
}

/// The long's loss as the price falls through `events` from the reference: at one price stops
/// fire before entries fill, each stop closes up to its size. Infinite where size stays open.
fn walked_loss(open: bool, mut events: Vec<Event>) -> f64 {
    let at = |event: &Event| match event {
        Event::Fill { price, .. } => (*price, 1),
        Event::Stop { price, .. } => (*price, 0),
    };
    events.sort_by(|a, b| {
        let (pa, ka) = at(a);
        let (pb, kb) = at(b);
        pb.total_cmp(&pa).then(ka.cmp(&kb))
    });
    let (mut held, mut cost) = if open {
        (SIZE, SIZE * 60_000.0)
    } else {
        (0.0, 0.0)
    };
    let mut loss = 0.0;
    for event in events {
        match event {
            Event::Fill { price, size } => {
                held += size;
                cost += size * price;
            }
            Event::Stop { price, size } => {
                let closed = size.min(held);
                if closed <= 0.0 {
                    continue;
                }
                let average = cost / held;
                loss += closed * (average - price);
                cost -= closed * average;
                held -= closed;
            }
        }
    }
    if held > 1e-12 { f64::INFINITY } else { loss }
}

fn priced(opening: AutoStopOpening) -> f64 {
    match opening {
        AutoStopOpening::Price(at) => {
            assert_eq!(at.sent_size, SIZE, "the whole add fits");
            at.price
        }
        other => panic!("expected a price, got {other:?}"),
    }
}

/// The open long, its trader stop and the add with its own stop at `price`.
fn add_loss(trader_at: f64, price: f64) -> f64 {
    walked_loss(
        true,
        vec![
            Event::Stop {
                price: trader_at,
                size: SIZE,
            },
            Event::Fill {
                price: 60_000.0,
                size: SIZE,
            },
            Event::Stop { price, size: SIZE },
        ],
    )
}

#[test]
fn a_traders_looser_stop_stays_put_and_the_opening_is_priced_through_it() {
    let trader_at = 52_000.0;
    let book = book(true, vec![traders_stop(trader_at)]);
    let price = priced(auto_stop_opening(
        &book,
        PositionSide::Long,
        &add(),
        &host_owned(),
    ));
    // the trader's stop is looser than the price and is never moved
    assert!(price > trader_at);
    let options = AutoStopOptions {
        owns_stop: host_owned().owns_stop,
        ..AutoStopOptions::default()
    };
    let tightened = auto_stop_book(&book, PositionSide::Long, price, &options);
    assert_eq!(tightened.orders[0].price, trader_at);
    // within the max loss with the stop where it rests, and the farthest tick that is
    assert!(add_loss(trader_at, price) <= MAX_LOSS + 1e-6);
    assert!(add_loss(trader_at, price - TICK) > MAX_LOSS);

    // without ownership the trader's stop is priced as moved: the real book loses past the max
    let blind = priced(auto_stop_opening(
        &book,
        PositionSide::Long,
        &add(),
        &AutoStopOpeningOptions::default(),
    ));
    assert!(add_loss(trader_at, blind) > MAX_LOSS);
}

#[test]
fn a_traders_stop_past_the_max_loss_refuses_the_opening() {
    let trader_at = 49_000.0;
    // the trade alone already loses past its max loss at the trader's stop
    assert!(
        walked_loss(
            true,
            vec![Event::Stop {
                price: trader_at,
                size: SIZE
            }]
        ) > MAX_LOSS
    );
    let book = book(true, vec![traders_stop(trader_at)]);
    let opening = auto_stop_opening(&book, PositionSide::Long, &add(), &host_owned());
    assert!(
        !matches!(opening, AutoStopOpening::Price(_)),
        "refused: {opening:?}"
    );

    let blind = priced(auto_stop_opening(
        &book,
        PositionSide::Long,
        &add(),
        &AutoStopOpeningOptions::default(),
    ));
    assert!(add_loss(trader_at, blind) > MAX_LOSS);
}

#[test]
fn a_trader_bracketed_entry_is_priced_at_its_own_bracket() {
    // flat, the trader's entry at 59,000 brackets itself at 52,000, by its row and its attached leg
    let bracket_at = 52_000.0;
    let entry = Order {
        stop_loss: Some(bracket_at),
        ..order("theirs-entry", OrderType::Limit, OrderSide::Buy, 59_000.0)
    };
    let bracket = Order {
        parent_id: Some("theirs-entry".into()),
        reduce_only: true,
        ..order(
            "theirs-bracket",
            OrderType::StopLoss,
            OrderSide::Sell,
            bracket_at,
        )
    };
    let book = book(false, vec![entry, bracket]);
    // Each bracket closes its own entry, or the trader's, filling last, closes the whole trade in
    // the first one's place, as the gate lists the venue: the worse of the two.
    let loss = |sent: f64, price: f64| {
        let exits = |own_at: f64| {
            walked_loss(
                false,
                vec![
                    Event::Fill {
                        price: 60_000.0,
                        size: sent,
                    },
                    Event::Fill {
                        price: 59_000.0,
                        size: SIZE,
                    },
                    Event::Stop {
                        price: bracket_at,
                        size: SIZE,
                    },
                    Event::Stop {
                        price: own_at,
                        size: sent,
                    },
                ],
            )
        };
        exits(price).max(exits(bracket_at))
    };
    // `ownsEntryBracket` alone keeps the bracket where it rests, as does the host's ownership
    let entry_only = AutoStopOpeningOptions {
        owns_stop: None,
        ..host_owned()
    };
    for options in [entry_only, host_owned()] {
        let AutoStopOpening::Price(at) =
            auto_stop_opening(&book, PositionSide::Long, &add(), &options)
        else {
            panic!("an add fits");
        };
        assert!(loss(at.sent_size, at.price) <= MAX_LOSS + 1e-6);
        assert!(loss(at.sent_size, at.price - TICK) > MAX_LOSS);
        // one more lot at the same stop is past the max loss
        assert!(loss(at.sent_size + 0.001, at.price) > MAX_LOSS);
        let tightened = auto_stop_book(
            &book,
            PositionSide::Long,
            at.price + 1_000.0,
            &AutoStopOptions {
                owns_stop: options.owns_stop.clone(),
                owns_entry_bracket: options.owns_entry_bracket.clone(),
                ..AutoStopOptions::default()
            },
        );
        assert_eq!(tightened.orders[1].price, bracket_at);
    }
    // without ownership the host's tighten is assumed to move the trader's bracket leg
    let blind = auto_stop_book(
        &book,
        PositionSide::Long,
        57_000.0,
        &AutoStopOptions::default(),
    );
    assert_eq!(blind.orders[1].price, 57_000.0);
}

#[test]
fn the_bracket_of_a_traders_reserved_entry_stays_put() {
    // the entry's row has not shown: only its reservation and its attached leg are in the book
    let leg = Order {
        parent_id: Some("theirs-entry".into()),
        ..order("leg", OrderType::StopLoss, OrderSide::Sell, 52_000.0)
    };
    let mut book = book(false, vec![leg]);
    book.extra_entries = Some(vec![Rc::new(WorkingEntry {
        price: 59_000.0,
        native_size: SIZE,
        market_filled: false,
        trigger: None,
        side: OrderSide::Buy,
        id: Some("theirs-entry".into()),
        stop: Some(Some(52_000.0)),
        known_stops: None,
        bracket_unread: false,
        close_only: false,
        filled: false,
        worst_fill: None,
        latest_rest: None,
        alternate_terms: false,
    })]);
    let leg_at = |owned: bool| {
        let options = AutoStopOptions {
            owns_entry_bracket: Some(HostFn(Rc::new(
                move |entry: BracketEntry<'_>| match entry {
                    BracketEntry::Order(_) => true,
                    BracketEntry::Entry(_) => owned,
                },
            ))),
            ..AutoStopOptions::default()
        };
        auto_stop_book(&book, PositionSide::Long, 57_000.0, &options).orders[0].price
    };
    assert_eq!(leg_at(false), 52_000.0);
    assert_eq!(leg_at(true), 57_000.0);
}
