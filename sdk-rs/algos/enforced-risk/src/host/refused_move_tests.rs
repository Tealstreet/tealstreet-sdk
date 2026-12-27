//! A stop move the exchange refused is sent again only once its wait ends, on every pass and every
//! exchange (TEAL-1176). A side with no stop, or a tighter price after the position grew, never waits.

use super::fixtures::*;
use super::maintainer::{Action, Event, MOVE_RETRY_MAX_MS, SendResult};
use crate::types::{Order, OrderType};

const PASS_MS: f64 = 500.0;
const MINUTES: f64 = 10.0;

/// An entry auto stop loss placed and its attached stop, as the WEEX engine lists them.
fn waiting_entry(stop_at: f64) -> Vec<Order> {
    let entry = Order {
        order_type: OrderType::Conditional,
        stop_loss: Some(stop_at),
        ..entry("55", Some("tsaslentryaaaaaaaaaaaa"))
    };
    let attached = Order {
        reduce_only: true,
        client_order_id: entry.client_order_id.clone(),
        ..leg("55__sl", "55", stop_at)
    };
    vec![entry, attached]
}

fn refused(message: &str) -> SendResult {
    SendResult::Failed {
        message: message.into(),
        may_have_taken_effect: false,
        fields: Default::default(),
    }
}

/// Ten minutes of passes: when each write naming the attached stop went out, and the world after.
fn asked_at(orders: Vec<Order>) -> (Vec<f64>, World) {
    let mut world = World::new();
    world.exchange = "weex".into();
    world.set_orders(orders);
    world.venue = Box::new(|action, orders| match action {
        Action::Amend { order, .. } if order.id == "55__sl" => refused("WEEX can’t move it alone"),
        Action::Cancel { orders } if orders.iter().any(|o| o.id == "55__sl") => {
            refused("so it wasn’t cancelled")
        }
        other => ok_venue(other, orders),
    });
    let mut at = Vec::new();
    for tick in 0..(MINUTES * 60_000.0 / PASS_MS) as usize {
        let before = world.sent.len();
        world.pass();
        for action in &world.sent[before..] {
            let names = match action {
                Action::Amend { order, .. } => order.id == "55__sl",
                Action::Cancel { orders } => orders.iter().any(|o| o.id == "55__sl"),
                _ => false,
            };
            if names {
                at.push(tick as f64 * PASS_MS);
            }
        }
        world.advance(PASS_MS);
    }
    (at, world)
}

fn own_stop() -> Order {
    Order {
        amount: 1.0,
        remaining: 1.0,
        ..stop("own", 58_000.0)
    }
}

#[test]
fn a_refused_move_of_a_waiting_entrys_stop_is_asked_again_only_on_its_backoff() {
    let mut orders = waiting_entry(57_000.0);
    orders.push(own_stop());
    let (at, world) = asked_at(orders);
    let waits: Vec<f64> = at.windows(2).map(|pair| pair[1] - pair[0]).collect();
    assert!(at.len() > 1, "never asked again: {at:?}");
    assert!(
        waits.windows(2).all(|pair| pair[1] >= pair[0]),
        "each wait is at least the last: {waits:?}"
    );
    assert!(waits.last() >= Some(&MOVE_RETRY_MAX_MS), "{waits:?}");
    // The side's own stop is left alone while the entry's is refused.
    assert!(world.sent.iter().all(|action| match action {
        Action::Amend { order, .. } => order.id == "55__sl",
        _ => false,
    }));
}

/// A venue that refuses every write to `id` and takes the rest.
fn refuses(id: &'static str) -> super::fixtures::VenueAnswer {
    Box::new(move |action, orders| match action {
        Action::Amend { order, .. } if order.id == id => refused("not now"),
        other => ok_venue(other, orders),
    })
}

/// The passes, of ten minutes of them, in which `world` sent anything.
fn sent_at(world: &mut World) -> Vec<f64> {
    let mut at = Vec::new();
    for tick in 0..(MINUTES * 60_000.0 / PASS_MS) as usize {
        let before = world.sent.len();
        world.pass();
        if world.sent.len() > before {
            at.push(tick as f64 * PASS_MS);
        }
        world.advance(PASS_MS);
    }
    at
}

fn waits_grow(at: &[f64]) -> bool {
    let waits: Vec<f64> = at.windows(2).map(|pair| pair[1] - pair[0]).collect();
    waits.windows(2).all(|pair| pair[1] >= pair[0]) && waits.last() == Some(&MOVE_RETRY_MAX_MS)
}

#[test]
fn a_sides_own_refused_move_waits_on_every_exchange() {
    // Hyperliquid places the new stop before it cancels the old one: that placement is the move.
    for exchange in ["bybit", "weex", "okx", "hyperliquid"] {
        let mut world = World::new();
        world.exchange = exchange.into();
        let own = match exchange {
            "bybit" => full("own", 57_000.0),
            _ => Order {
                price: 57_000.0,
                ..own_stop()
            },
        };
        world.set_orders(vec![own]);
        world.venue = Box::new(|_, _| refused("not now"));
        let at = sent_at(&mut world);
        assert!(waits_grow(&at), "{exchange}: {at:?}");
        let said = world.warnings();
        assert_eq!(said.len(), 1, "{exchange}: warned once, and kept: {said:?}");
    }
}

#[test]
fn a_held_move_is_dropped_once_the_stop_is_right_and_sent_when_its_wait_ends() {
    let mut world = World::new();
    world.set_orders(vec![stop("a", 57_000.0)]);
    world.venue = refuses("a");
    world.pass();
    world.venue = Box::new(ok_venue);
    world.pass();
    assert_eq!(world.amends().len(), 1, "held");
    world.advance(2_000.0);
    world.pass();
    assert_eq!(world.amends().len(), 2, "its wait is over");
    // taken: a later move does not wait
    world.set_orders(vec![stop("a", 58_000.0)]);
    world.pass();
    world.pricing.price.set(58_500.0);
    world.pass();
    assert_eq!(
        world.amends().last(),
        Some(&("a".into(), Some(58_500.0), None))
    );
    assert_eq!(world.amends().len(), 3);
}

#[test]
fn a_tighter_price_is_sent_at_once_only_after_the_position_grew() {
    for (size, price, sent) in [
        (2.0, 58_500.0, true),
        (2.0, 57_500.0, false),
        (1.0, 58_500.0, false),
        (0.5, 58_500.0, false),
    ] {
        let mut world = World::new();
        world.set_orders(vec![stop("a", 57_000.0)]);
        world.venue = refuses("a");
        world.pass();
        world.clear();
        world.positions = vec![long(size)];
        world.pricing.price.set(price);
        world.pass();
        assert_eq!(world.amends().len(), usize::from(sent), "{size} at {price}");
        // refused again at that size: it waits like the first
        world.pass();
        assert_eq!(world.amends().len(), usize::from(sent), "{size} at {price}");
    }
}

#[test]
fn a_side_with_no_stop_is_protected_while_an_entrys_move_is_held() {
    let mut world = World::new();
    world.exchange = "weex".into();
    let mut with_own = waiting_entry(57_000.0);
    with_own.push(own_stop());
    world.set_orders(with_own);
    world.venue = refuses("55__sl");
    world.pass();
    assert_eq!(world.amends().len(), 1);
    world.clear();
    world.set_orders(waiting_entry(57_000.0));
    world.pass();
    assert!(world.amends().is_empty(), "held");
    assert_eq!(world.placed().len(), 1);
}

#[test]
fn an_entrys_held_move_never_holds_the_sides_own_stop() {
    let mut world = World::new();
    world.exchange = "weex".into();
    let mut orders = waiting_entry(57_000.0);
    orders.push(own_stop());
    world.set_orders(orders);
    world.venue = refuses("55__sl");
    world.pass();
    world.clear();
    world.pricing.price.set(58_500.0);
    world.pass();
    assert_eq!(world.amends(), vec![("own".into(), Some(58_500.0), None)]);
}

#[test]
fn a_refused_resize_waits_unless_the_position_grew_again() {
    let mut world = World::new();
    world.exchange = "weex".into();
    world.set_orders(vec![own_stop()]);
    world.positions = vec![long(2.0)];
    world.venue = refuses("own");
    world.pass();
    assert_eq!(world.amends(), vec![("own".into(), None, Some(2.0))]);
    world.pass();
    assert_eq!(world.amends().len(), 1, "held");
    world.positions = vec![long(3.0)];
    world.pass();
    assert_eq!(
        world.amends().last(),
        Some(&("own".into(), None, Some(3.0)))
    );
    assert_eq!(world.warnings().len(), 1);
}

// Coinbase takes no amend: its replacements keep their own longer wait, with the same exception
#[test]
fn coinbase_replaces_at_a_tighter_price_at_once_after_the_position_grew() {
    let mut world = World::new();
    world.exchange = "coinbase".into();
    world.set_orders(vec![Order {
        price: 57_000.0,
        ..own_stop()
    }]);
    world.venue = Box::new(|action, orders| match action {
        Action::PlaceStop { amount: 1.0, .. } => refused("not now"),
        other => ok_venue(other, orders),
    });
    world.pass();
    assert_eq!(world.placed(), vec![(58_000.0, 1.0)]);
    world.clear();
    world.pass();
    assert!(world.placed().is_empty(), "held");
    world.clear();
    world.positions = vec![long(3.0)];
    world.pricing.price.set(58_500.0);
    world.pass();
    assert_eq!(
        world.placed(),
        vec![(58_500.0, 2.0)],
        "what grew comes first"
    );
    world.clear();
    let grown = Order {
        amount: 2.0,
        remaining: 2.0,
        ..stop("stop", 58_500.0)
    };
    let old = Order {
        price: 57_000.0,
        ..own_stop()
    };
    world.set_orders(vec![old, grown]);
    world.pass();
    assert_eq!(world.placed(), vec![(58_500.0, 1.0)]);
}

#[test]
fn a_held_move_asks_for_what_is_left_of_its_wait() {
    let mut world = World::new();
    world.set_orders(vec![stop("a", 57_000.0)]);
    world.venue = refuses("a");
    world.pass();
    world.clear();
    world.advance(500.0);
    world.pass();
    let left: Vec<f64> = world
        .events
        .iter()
        .filter_map(|event| match event {
            Event::RetryAfter { delay_ms, .. } => Some(*delay_ms),
            _ => None,
        })
        .collect();
    assert_eq!(left, vec![1_500.0]);
}

/// Every retry asked for since the last look.
fn retries(world: &mut World) -> Vec<f64> {
    let events = std::mem::take(&mut world.events).into_iter();
    let delays = events.filter_map(|event| match event {
        Event::RetryAfter { delay_ms, .. } => Some(delay_ms),
        _ => None,
    });
    delays.collect()
}

// Bitrue resizes by a replacement; Coinbase only ever replaces, and here its stop is too large.
#[test]
fn a_refused_resize_never_holds_a_nearer_price() {
    for (exchange, size) in [("weex", 2.0), ("bitrue", 2.0), ("coinbase", 0.5)] {
        let mut world = World::new();
        world.exchange = exchange.into();
        world.set_orders(vec![own_stop()]);
        world.positions = vec![long(size)];
        world.venue = Box::new(|_, _| refused("not now"));
        world.pass();
        world.advance(3_500.0);
        if exchange == "coinbase" {
            world.pass(); // a shrink waits for a settled picture
        }
        assert_eq!(world.sent.len(), 1, "{exchange}");
        world.clear();
        if exchange != "coinbase" {
            world.pass(); // its first wait is over: refused again, and held for 4 s
        }
        world.clear();
        world.pass();
        assert!(world.sent.is_empty(), "{exchange}: held");
        world.pricing.price.set(58_500.0);
        world.pass();
        let price = match world.sent.as_slice() {
            [Action::Amend { price, amount, .. }] => amount.is_none().then_some(*price).flatten(),
            [Action::PlaceStop { price, amount, .. }] => (*amount == 1.0).then_some(*price),
            sent => panic!("{exchange}: {sent:?}"),
        };
        assert_eq!(price, Some(58_500.0), "{exchange}");
    }
}

#[test]
fn an_entrys_refusals_never_stretch_the_wait_of_the_sides_own_stop() {
    for message in ["not now", "this order in PartiallyFilled status"] {
        let mut world = World::new();
        world.set_orders(vec![
            entry("e1", Some("tsaslentryaaaaaaaaaaaa")),
            leg("e1__stop_loss", "e1", 57_000.0),
            full("own", 58_000.0),
        ]);
        world.venue = Box::new(move |_, _| refused(message));
        for _ in 0..8 {
            world.pass();
            world.advance(60_000.0);
        }
        world.pass(); // the entry's stop has just started a wait of a minute
        assert!(world.amends().iter().all(|(id, ..)| id == "e1__stop_loss"));
        world.clear();
        world.pricing.price.set(58_500.0);
        world.pass();
        let own = |world: &World| world.amends().iter().filter(|(id, ..)| id == "own").count();
        assert_eq!(own(&world), 1, "{message}");
        assert!(retries(&mut world).contains(&2_000.0), "{message}");
        world.advance(1_900.0);
        world.pass();
        assert_eq!(own(&world), 1, "{message}: held");
        world.advance(100.0);
        world.pass();
        assert_eq!(own(&world), 2, "{message}: its own wait is over");
    }
}

/// A BloFin long under its own whole stop, beside an own unfilled entry whose stop's move `answer`s.
fn blofin_entry(answer: SendResult) -> World {
    let mut world = World::new();
    world.exchange = "blofin".into();
    let attached = Order {
        reduce_only: true,
        ..leg("55__stop_loss", "55", 57_000.0)
    };
    world.set_orders(vec![
        entry("55", Some("tsaslentryaaaaaaaaaaaa")),
        attached,
        stop("own", 58_000.0),
    ]);
    world.venue = Box::new(move |action, orders| match action {
        Action::Amend { order, .. } if order.id == "55__stop_loss" => answer.clone(),
        other => ok_venue(other, orders),
    });
    world
}

fn unanswered() -> SendResult {
    SendResult::Failed {
        message: "no answer".into(),
        may_have_taken_effect: true,
        fields: Default::default(),
    }
}

// TEAL-1075: the answer is unknown, so only an order list asked for after it says where the stop is
#[test]
fn an_unknown_move_of_a_blofin_entrys_stop_waits_for_a_later_order_list() {
    let mut world = blofin_entry(unanswered());
    world.orders_read_at = Some(world.now - 1_000.0);
    assert_eq!(sent_at(&mut world), [0.0]);
    assert!(!world.warnings().is_empty(), "the unknown move is said");

    // neither a bigger position nor one closed and opened again proves anything
    world.positions = vec![long(2.0)];
    world.pass();
    world.positions = Vec::new();
    world.pass();
    world.positions = vec![long(3.0)];
    world.pass();
    assert_eq!(world.amends().len(), 1);

    // a list asked for before the answer, then one asked for after it
    world.orders_read_at = Some(super::fixtures::T0);
    world.pass();
    assert_eq!(world.amends().len(), 1);
    world.orders_read_at = Some(world.now);
    world.advance(MOVE_RETRY_MAX_MS);
    world.pass();
    assert_eq!(world.amends().len(), 2);
}

// a refused move goes again at once here (TEAL-1176); an unknown one may still land over the new price
#[test]
fn a_bigger_position_never_resends_a_blofin_move_whose_answer_never_came() {
    for (answer, sent) in [(unanswered(), 1), (refused("not now"), 2)] {
        let mut world = blofin_entry(answer);
        world.pass();
        world.positions = vec![long(2.0)];
        world.pricing.price.set(58_500.0);
        world.pass();
        let amends = world.amends();
        let of_entry = amends.iter().filter(|(id, ..)| id == "55__stop_loss");
        assert_eq!(of_entry.count(), sent, "{amends:?}");
    }
}

#[test]
fn a_blofin_entrys_stop_that_landed_unanswered_is_not_moved_again() {
    let mut world = blofin_entry(unanswered());
    world.pass();
    let mut orders: Vec<Order> = world.orders.iter().map(|o| (**o).clone()).collect();
    orders[1].price = 58_000.0;
    world.set_orders(orders);
    world.orders_read_at = Some(world.now + 1.0);
    world.advance(MOVE_RETRY_MAX_MS);
    world.pass();
    assert_eq!(world.amends().len(), 1);
}

#[test]
fn a_refused_move_of_a_blofin_entrys_stop_waits_longer_each_time() {
    let mut world = blofin_entry(refused("not now"));
    let at = sent_at(&mut world);
    assert!(at.len() > 1 && waits_grow(&at), "{at:?}");
    assert!(!world.warnings().is_empty());
}
