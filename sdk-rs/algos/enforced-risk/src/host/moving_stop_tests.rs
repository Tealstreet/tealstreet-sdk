//! An own stop whose row still reads updating after its move was accepted (OKX moves no row on the answer).

use super::fixtures::*;
use super::maintainer::{Action, MOVING_STOP_WAIT_MS, SendResult};
use super::telemetry::FailureFields;
use crate::types::{Order, OrderSide, OrderStatus, PositionSide};
use std::rc::Rc;

/// A refusal for the stop's distance that teaches no nearer price.
const TOO_FAR: &str = "Order price is not within the price limit";

fn refused(message: &str) -> SendResult {
    SendResult::Failed {
        message: message.into(),
        may_have_taken_effect: false,
        fields: FailureFields::default(),
    }
}

fn sized(id: &str, size: f64, price: f64) -> Order {
    Order {
        amount: size,
        remaining: size,
        ..stop(id, price)
    }
}

fn updating(order: Order) -> Order {
    Order {
        status: OrderStatus::Updating,
        ..order
    }
}

/// OKX: an accepted move leaves the row updating at its old price, and a second whole stop is refused.
fn okx(orders: Vec<Order>) -> World {
    let mut world = World::new();
    world.exchange = "okx".into();
    world.set_orders(orders);
    reads(&mut world, |_| refused("no read"));
    world
}

/// `read` answers an orders read, changing the list as the exchange has it.
fn reads(world: &mut World, read: impl Fn(&mut Vec<Rc<Order>>) -> SendResult + 'static) {
    world.venue = Box::new(move |action, orders| match action {
        Action::Amend { order, .. } => {
            for row in orders.iter_mut().filter(|row| row.id == order.id) {
                Rc::make_mut(row).status = OrderStatus::Updating;
            }
            ok_venue(action, orders)
        }
        Action::PlaceStop { .. } if orders.iter().any(|o| o.amount == 0.0) => {
            refused("one full-position stop")
        }
        Action::ReadOrders { .. } => read(orders),
        _ => ok_venue(action, orders),
    });
}

fn proven() -> SendResult {
    SendResult::Done { ids: Vec::new() }
}

fn asked(world: &World) -> usize {
    let read = |action: &&Action| matches!(action, Action::ReadOrders { .. });
    world.sent.iter().filter(read).count()
}

/// Nothing is placed, warned of, backed off from or recorded as unprotected.
fn assert_quiet(world: &World) {
    assert!(world.placed().is_empty(), "{:?}", world.sent);
    assert!(world.warnings().is_empty(), "{:?}", world.warnings());
    for record in world.records() {
        let kind = record["type"].as_str().unwrap_or_default().to_lowercase();
        assert!(
            !kind.contains("retry") && !kind.contains("unprotected"),
            "{record}"
        );
    }
}

fn row(world: &mut World, change: impl Fn(&mut Order)) {
    change(Rc::make_mut(&mut world.orders[0]));
}

#[test]
fn an_accepted_move_is_waited_for_until_its_row_shows() {
    let mut world = okx(vec![stop("a", 57_000.0)]);
    world.pass();
    assert_eq!(world.amends(), vec![("a".into(), Some(58_000.0), None)]);
    assert_quiet(&world);
    assert_eq!(world.recheck(), Some(MOVING_STOP_WAIT_MS));
    world.advance(4_000.0);
    world.pass();
    assert_quiet(&world);
    assert_eq!(world.recheck(), Some(1_000.0));
    row(&mut world, |o| {
        o.status = OrderStatus::Open;
        o.price = 58_000.0;
    });
    world.advance(10_000.0);
    world.pass();
    assert_eq!(world.sent.len(), 1, "the move alone: {:?}", world.sent);
    assert_quiet(&world);
}

#[test]
fn the_wait_starts_again_with_the_next_move() {
    let mut world = okx(vec![stop("a", 57_000.0)]);
    world.pass();
    row(&mut world, |o| {
        o.status = OrderStatus::Open;
        o.price = 58_000.0;
    });
    world.advance(60_000.0);
    world.pass();
    world.pricing.price.set(58_500.0);
    world.pass();
    assert_eq!(world.amends().len(), 2);
    assert_eq!(world.recheck(), Some(MOVING_STOP_WAIT_MS));
    assert_quiet(&world);
}

#[test]
fn a_sized_stop_beside_the_moving_whole_one_places_nothing() {
    let mut world = okx(vec![stop("a", 57_000.0), sized("b", 1.0, 56_900.0)]);
    world.pass();
    assert_eq!(world.amends()[0].0, "a");
    assert_quiet(&world);
}

#[test]
fn a_stop_already_near_enough_is_waited_for_whoever_moves_it() {
    let mut world = okx(vec![updating(stop("a", 58_200.0))]);
    world.pass();
    assert!(world.sent.is_empty(), "{:?}", world.sent);
    assert_quiet(&world);
}

#[test]
fn a_moving_stop_too_far_or_not_its_own_holds_nothing() {
    for held in [stop("a", 57_000.0), untagged(stop("a", 58_200.0))] {
        let mut world = World::new();
        world.set_orders(vec![updating(held)]);
        world.pass();
        assert_eq!(world.placed(), vec![(58_000.0, 0.0)]);
    }
}

#[test]
fn a_stop_stuck_at_the_limit_is_read_once_and_that_answer_decides() {
    // gone
    let mut world = okx(vec![stop("a", 57_000.0)]);
    reads(&mut world, |orders| {
        orders.clear();
        proven()
    });
    world.pass();
    world.advance(MOVING_STOP_WAIT_MS);
    world.pass();
    assert_eq!((asked(&world), world.placed().len()), (1, 1));
    assert!(world.warnings().is_empty());

    // open, where it was moved
    let mut world = okx(vec![stop("a", 57_000.0)]);
    reads(&mut world, |orders| {
        let row = Rc::make_mut(&mut orders[0]);
        (row.status, row.price) = (OrderStatus::Open, 58_000.0);
        proven()
    });
    world.pass();
    world.advance(MOVING_STOP_WAIT_MS);
    world.pass();
    assert_eq!(asked(&world), 1);
    assert_quiet(&world);

    // still updating at the old, farther price: the move never took
    let mut world = okx(vec![stop("a", 57_000.0)]);
    reads(&mut world, |_| proven());
    world.pass();
    world.advance(MOVING_STOP_WAIT_MS);
    world.pass();
    assert_eq!((asked(&world), world.placed().len()), (1, 1));
}

#[test]
fn a_stop_a_read_proves_is_there_stands_with_no_other_wait_or_read() {
    let mut world = okx(vec![updating(stop("a", 58_000.0))]);
    reads(&mut world, |_| proven());
    for _ in 0..5 {
        world.pass();
        world.advance(MOVING_STOP_WAIT_MS);
    }
    assert_eq!(asked(&world), 1);
    assert_quiet(&world);
    world.events.clear();
    world.pass();
    assert_eq!(world.recheck(), None, "no timer of its own");
    // its row going is looked for, then it is replaced
    world.orders.clear();
    world.pass();
    assert_eq!((asked(&world), world.placed().len()), (2, 1));
}

#[test]
fn a_stop_a_read_proved_holds_nothing_once_it_covers_less() {
    let covers_less: [fn(&mut World); 2] = [
        |world| world.pricing.price.set(58_300.0),
        |world| row(world, |o| o.status = OrderStatus::Canceling),
    ];
    for change in covers_less {
        let mut world = okx(vec![updating(stop("a", 58_000.0))]);
        reads(&mut world, |_| proven());
        world.pass();
        world.advance(MOVING_STOP_WAIT_MS);
        world.pass();
        assert_quiet(&world);
        change(&mut world);
        world.pass();
        assert_eq!((asked(&world), world.placed().len()), (1, 1));
    }
}

#[test]
fn a_new_move_of_a_proven_stop_is_waited_for_once_more() {
    let mut world = okx(vec![stop("a", 57_000.0)]);
    reads(&mut world, |orders| {
        Rc::make_mut(&mut orders[0]).price = 58_000.0;
        proven()
    });
    world.pass();
    world.advance(MOVING_STOP_WAIT_MS);
    world.pass();
    row(&mut world, |o| o.status = OrderStatus::Open);
    world.pricing.price.set(58_500.0);
    world.pass();
    assert_eq!((world.amends().len(), asked(&world)), (2, 1));
    assert_eq!(world.recheck(), Some(MOVING_STOP_WAIT_MS));
    assert_quiet(&world);
}

#[test]
fn a_refused_new_stop_is_told_once_however_long_it_waits() {
    // the last is a refusal for the distance: its price is held back, and the wait is told in its words
    for refusal in ["one full-position stop", TOO_FAR] {
        let mut world = okx(vec![stop("a", 57_000.0)]);
        world.venue = Box::new(move |action, orders| match action {
            Action::Amend { .. } => {
                Rc::make_mut(&mut orders[0]).status = OrderStatus::Updating;
                ok_venue(action, orders)
            }
            Action::PlaceStop { .. } => refused(refusal),
            Action::ReadOrders { .. } => refused("no read"),
            _ => ok_venue(action, orders),
        });
        world.pass();
        world.advance(MOVING_STOP_WAIT_MS);
        for _ in 0..60 {
            world.pass();
            world.advance(2_000.0);
        }
        assert!(world.placed().len() > 1, "it was tried again");
        let warnings = world.warnings();
        let keys: Vec<&str> = warnings.iter().map(|warning| warning.key).collect();
        assert_eq!(keys, ["trade.enforced-risk-runtime-auto-place-refused"]);
    }
}

#[test]
fn a_new_stop_not_answered_for_beside_a_listed_one_is_unconfirmed() {
    let mut world = World::new();
    world.set_orders(vec![updating(stop("a", 57_000.0))]);
    world.venue = Box::new(|_, _| SendResult::Failed {
        message: "timed out".into(),
        may_have_taken_effect: true,
        fields: FailureFields::default(),
    });
    world.pass();
    assert_eq!(world.placed().len(), 1);
    let warnings = world.warnings();
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0]
            .text
            .contains("could not confirm a new stop at 58000 (timed out)"),
        "{}",
        warnings[0].text
    );
}

#[test]
fn one_hedge_sides_moving_stop_holds_nothing_on_the_other() {
    let mut short = long(1.0);
    short.position.side = PositionSide::Short;
    let mut world = okx(vec![updating(stop("a", 58_200.0))]);
    world.positions = vec![long(1.0), short];
    world.venue = Box::new(ok_venue);
    world.pass();
    assert_quiet(&world);
    world.pricing.price.set(62_000.0);
    let (k, m) = (K.replace("long", "short"), M.replace("long", "short"));
    world.pass_on(PositionSide::Short, &k, &m);
    assert_eq!(world.placed(), vec![(62_000.0, 0.0)]);
}

#[test]
fn a_stop_moved_farther_is_judged_where_it_went() {
    let mut world = okx(vec![stop("a", 58_500.0)]);
    world.pass();
    world.pricing.price.set(58_300.0);
    world.pass();
    assert_eq!(world.placed(), vec![(58_300.0, 0.0)]);
}

#[test]
fn a_failed_read_carries_on_and_is_not_asked_for_again() {
    let mut world = okx(vec![stop("a", 57_000.0)]);
    world.pass();
    world.advance(MOVING_STOP_WAIT_MS);
    world.pass();
    assert_eq!((asked(&world), world.placed().len()), (1, 1));
    let warnings = world.warnings();
    assert_eq!(warnings.len(), 1);
    assert_eq!(
        warnings[0].text,
        "BTCUSDT long: auto stop loss could not place a new stop at 58000 (one full-position stop). \
         The existing stop is still listed; it retries on the next update."
    );
    world.advance(60_000.0);
    world.pass();
    assert_eq!((asked(&world), world.placed().len()), (1, 2));
}

#[test]
fn a_refused_move_is_never_waited_for() {
    let mut world = okx(vec![stop("a", 57_000.0)]);
    world.venue = Box::new(|action, orders| {
        if let (Action::Amend { .. }, Some(row)) = (action, orders.first_mut()) {
            Rc::make_mut(row).status = OrderStatus::Updating;
        }
        refused("refused")
    });
    world.pass();
    assert_eq!(
        world.warnings()[0].key,
        "trade.enforced-risk-runtime-auto-move-failed"
    );
    assert!(world.placed().is_empty());
    world.pass();
    assert_eq!((asked(&world), world.placed().len()), (0, 1));
}

#[test]
fn a_moving_stop_cancelled_ends_the_wait_at_once() {
    for status in [OrderStatus::Canceled, OrderStatus::Canceling] {
        let mut world = okx(vec![stop("a", 57_000.0)]);
        world.pass();
        row(&mut world, |o| o.status = status);
        world.pass();
        assert_eq!((asked(&world), world.placed().len()), (0, 1), "{status:?}");
    }
}

#[test]
fn a_moving_stop_that_vanishes_is_looked_for_then_replaced() {
    for answer in [proven(), refused("no read")] {
        let mut world = okx(vec![stop("a", 57_000.0)]);
        reads(&mut world, move |_| answer.clone());
        world.pass();
        world.orders.clear();
        world.advance(200.0);
        world.pass();
        assert_eq!((asked(&world), world.placed().len()), (1, 1));
        assert!(world.warnings().is_empty());
    }
}

#[test]
fn a_position_that_grows_is_covered_while_its_stop_moves() {
    // a whole stop covers what was added
    let mut world = okx(vec![stop("a", 57_000.0)]);
    world.pass();
    world.positions = vec![long(2.0)];
    world.pass();
    assert_quiet(&world);
    // a sized one does not
    let mut world = World::new();
    world.exchange = "weex".into();
    world.set_orders(vec![updating(sized("a", 1.0, 58_000.0))]);
    world.pass();
    assert_quiet(&world);
    world.positions = vec![long(2.0)];
    world.pass();
    assert_eq!(world.placed(), vec![(58_000.0, 2.0)]);
}

#[test]
fn a_loosened_stop_is_waited_for_too() {
    let mut world = okx(vec![stop("a", 58_500.0)]);
    world.pass();
    assert_eq!(world.amends(), vec![("a".into(), Some(58_000.0), None)]);
    assert_quiet(&world);
}

#[test]
fn a_short_sides_moving_stop_is_waited_for_too() {
    let mut position = long(1.0);
    position.position.side = PositionSide::Short;
    let at = |price| {
        updating(Order {
            side: OrderSide::Buy,
            ..stop("a", price)
        })
    };
    let (k, m) = (K.replace("long", "short"), M.replace("long", "short"));
    for (price, waits) in [(61_900.0, true), (62_100.0, false)] {
        let mut world = okx(vec![at(price)]);
        world.positions = vec![position.clone()];
        world.pricing.price.set(62_000.0);
        world.pass_on(PositionSide::Short, &k, &m);
        assert_eq!(world.placed().is_empty(), waits, "{price}");
    }
}

/// TEAL-1258: the wait goes with its trade once the positions list proves this market holds nothing.
#[test]
fn a_moving_stop_is_forgotten_only_where_the_list_covers_its_market() {
    for (missed, looked_for) in [("NEW-PERP", 0), (SYMBOL, 1)] {
        let mut world = okx(vec![stop("a", 57_000.0)]);
        world.pass();
        world.orders.clear();
        world.maintainer.begin_account_round(
            &mut world.state,
            ACCOUNT,
            &world.exchange,
            &world.orders,
            &[],
            true,
            &|symbol| symbol != missed,
            true,
            false,
            false,
            &|_, _| false,
            world.now,
        );
        world.advance(200.0);
        world.pass();
        assert_eq!(
            (asked(&world), world.placed().len()),
            (looked_for, 1),
            "{missed}"
        );
    }
}
