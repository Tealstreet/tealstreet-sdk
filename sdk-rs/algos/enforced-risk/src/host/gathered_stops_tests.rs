//! TEAL-1205: on Hyperliquid each buy brings its own stop, and one whole stop takes the place of them all.
//! The nine repeated-buy rounds the web pins run through both hosts in `parity_web.rs` (`web.repeatedAdds`).

use std::rc::Rc;

use super::fixtures::*;
use super::maintainer::{
    Action, Event, FIRST_STOP_READ_WAIT_MS, MaintainerState, OrdersRead, SendResult,
    UNSEEN_STOP_READ_MS, WHOLE_PENDING_MS,
};
use super::messages;
use crate::types::{Order, OrderSide, PositionSide, WorkingEntry};

fn sized(id: &str, size: f64, price: f64) -> Order {
    Order {
        amount: size,
        remaining: size,
        ..stop(id, price)
    }
}

/// A long of 1 under two own sized stops, on a venue whose list drops a cancelled stop at once and never shows a new one by itself; the auto
/// price is 58,000. On a page and on the resident.
fn worlds() -> [World; 2] {
    [
        MaintainerState::default(),
        MaintainerState::arriving_by_id(),
    ]
    .map(|maintainer| {
        let mut world = World::new();
        world.exchange = "hyperliquid".into();
        world.maintainer = maintainer;
        world.venue = Box::new(|action, orders| {
            if let Action::Cancel { orders: gone } = action {
                orders.retain(|row| !gone.iter().any(|o| o.id == row.id));
            }
            ok_venue(action, orders)
        });
        world.set_orders(vec![sized("a", 0.5, 57_000.0), sized("b", 0.5, 57_500.0)]);
        world
    })
}

/// One write per entry: what it placed, or the ids of the one cancel.
fn wrote(world: &World) -> Vec<String> {
    let said = |action: &Action| match action {
        Action::PlaceStop { price, amount, .. } => Some(format!("place {amount} at {price}")),
        Action::Cancel { orders } => {
            let ids: Vec<&str> = orders.iter().map(|o| o.id.as_str()).collect();
            Some(format!("cancel {}", ids.join(" ")))
        }
        Action::Amend { order, .. } => Some(format!("amend {}", order.id)),
        Action::Pause { .. } | Action::ReadOrders { .. } | Action::ReadPosition { .. } => None,
    };
    world.sent.iter().filter_map(said).collect()
}

const PLACED: &str = "place 0 at 58000";

/// The list shows the whole stop, under the id the venue answered.
fn list_whole(world: &mut World) {
    world.orders.push(Rc::new(stop("stop", 58_000.0)));
}

fn run(world: &mut World, ms: f64) {
    let until = world.now + ms;
    while world.now < until {
        world.pass();
        world.advance(500.0);
    }
}

fn buy(id: Option<&str>, filled: bool) -> Rc<WorkingEntry> {
    Rc::new(WorkingEntry {
        price: 60_000.0,
        native_size: 0.5,
        market_filled: true,
        trigger: None,
        side: OrderSide::Buy,
        id: id.map(str::to_owned),
        stop: None,
        known_stops: None,
        bracket_unread: false,
        close_only: false,
        filled,
        worst_fill: None,
        latest_rest: None,
        alternate_terms: false,
    })
}

#[test]
fn one_whole_stop_is_placed_and_the_old_ones_go_in_one_cancel_once_it_is_listed() {
    for mut world in worlds() {
        run(&mut world, 3_000.0);
        assert_eq!(
            wrote(&world),
            [PLACED],
            "nothing goes before a list shows it"
        );
        list_whole(&mut world);
        world.orders_stale = true;
        run(&mut world, 1_000.0);
        assert_eq!(
            wrote(&world),
            [PLACED],
            "an out-of-date list proves nothing"
        );
        world.orders_stale = false;
        world.advance(WHOLE_PENDING_MS);
        world.pass();
        assert_eq!(world.cancelled().len(), 2);
        assert_eq!(world.sent.len(), 2, "one cancel: {:?}", wrote(&world));
        run(&mut world, 60_000.0);
        assert_eq!(world.sent.len(), 2);
        assert!(world.warnings().is_empty());
    }
}

/// Hyperliquid may answer the whole stop with its client id and list it under another (TEAL-1124).
#[test]
fn a_whole_stop_answered_with_its_client_id_gathers_the_old_ones_once_listed() {
    const CLIENT_ID: &str = "0x74736173aaaaaaaaaaaaaaaaaaaaaaaa";
    let [_, mut world] = worlds();
    world.venue = Box::new(|action, orders| match action {
        Action::PlaceStop { .. } => SendResult::Done {
            ids: vec![CLIENT_ID.into()],
        },
        Action::Cancel { orders: gone } => {
            orders.retain(|row| !gone.iter().any(|o| o.id == row.id));
            ok_venue(action, orders)
        }
        _ => ok_venue(action, orders),
    });
    run(&mut world, 3_000.0);
    assert_eq!(wrote(&world), [PLACED]);
    world.orders.push(Rc::new(Order {
        client_order_id: Some(CLIENT_ID.into()),
        ..stop("50", 58_000.0)
    }));
    run(&mut world, 60_000.0);
    assert_eq!(world.sent.len(), 2, "one cancel: {:?}", wrote(&world));
    let mut cancelled = world.cancelled();
    cancelled.sort();
    assert_eq!(cancelled, ["a", "b"]);
    assert!(world.warnings().is_empty());
}

#[test]
fn sized_stops_at_the_right_price_are_not_replaced_to_change_their_kind() {
    for mut world in worlds() {
        world.set_orders(vec![sized("a", 0.5, 58_000.0), sized("b", 0.5, 58_000.0)]);
        run(&mut world, 60_000.0);
        assert!(world.sent.is_empty(), "{:?}", wrote(&world));
    }
}

#[test]
fn the_traders_own_stops_stay() {
    for mut world in worlds() {
        for theirs in [sized("t1", 0.5, 57_000.0), sized("t2", 0.2, 58_500.0)] {
            world.orders.push(Rc::new(untagged(theirs)));
        }
        world.pass();
        list_whole(&mut world);
        run(&mut world, 60_000.0);
        let cancelled = world.cancelled();
        assert!(cancelled.contains(&"a".into()) && cancelled.contains(&"b".into()));
        assert!(
            cancelled.iter().all(|id| id == "a" || id == "b"),
            "{cancelled:?}"
        );
    }
}

#[test]
fn a_refused_or_unknown_whole_stop_leaves_every_old_one_and_says_so() {
    for unknown in [false, true] {
        for mut world in worlds() {
            world.venue = Box::new(move |_, _| SendResult::Failed {
                message: "no".into(),
                may_have_taken_effect: unknown,
                fields: Default::default(),
            });
            world.pass();
            assert_eq!(wrote(&world), [PLACED]);
            if !unknown {
                let said = world.warnings();
                assert_eq!(said.len(), 1, "{said:?}");
                assert!(said[0].text.contains("58000"), "{said:?}");
            }
            run(&mut world, 60_000.0);
            assert!(world.cancelled().is_empty(), "{unknown}");
            assert!(!world.warnings().is_empty());
        }
    }
}

#[test]
fn one_never_listed_is_said_once_and_not_sent_for_each_old_stop() {
    for mut world in worlds() {
        run(&mut world, 200_000.0);
        assert_eq!(wrote(&world), [PLACED]);
        let said = messages::auto_stop_past(SYMBOL, PositionSide::Long, 58_000.0);
        assert_eq!(world.warnings(), [said]);
        // it shows after all
        list_whole(&mut world);
        run(&mut world, 5_000.0);
        assert_eq!(world.sent[1..].len(), 1, "{:?}", wrote(&world));
        assert_eq!(world.cancelled().len(), 2);
    }
}

// the add's own stop may be listed before its fill is known: it is one of the rows here
#[test]
fn nothing_goes_while_an_add_is_in_flight() {
    for mut world in worlds() {
        world.sending = vec![buy(None, false)];
        world.pass();
        list_whole(&mut world);
        world.orders.push(Rc::new(sized("add", 0.5, 58_000.0)));
        run(&mut world, 30_000.0);
        assert_eq!(wrote(&world), [PLACED], "the add may not have filled");
        world.sending = vec![buy(None, true)];
        world.positions = vec![long(1.5)];
        run(&mut world, 30_000.0);
        let left: Vec<&str> = world.orders.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(left, ["stop"]);
    }
}

#[test]
fn an_algos_rest_holds_nothing_back() {
    for mut world in worlds() {
        world.sending = vec![buy(Some("twap"), false)];
        world.pass();
        list_whole(&mut world);
        run(&mut world, 5_000.0);
        assert_eq!(world.cancelled().len(), 2);
    }
}

// the 15 s hold: a nearer stop outlives the others until the side may be loosened
#[test]
fn a_nearer_stop_goes_only_after_the_hold() {
    for mut world in worlds() {
        world.orders.push(Rc::new(sized("near", 0.2, 58_500.0)));
        world.maintainer.hold_loosening(K, world.now);
        world.pass();
        list_whole(&mut world);
        run(&mut world, 14_000.0);
        assert!(!world.cancelled().contains(&"near".into()));
        assert_eq!(world.cancelled().len(), 2, "{:?}", wrote(&world));
        run(&mut world, 20_000.0);
        assert!(world.cancelled().contains(&"near".into()));
    }
}

// TEAL-1150: a fill not counted yet may mean the side's max loss is nearer than planned
#[test]
fn a_nearer_stop_stays_while_the_count_may_be_low() {
    for mut world in worlds() {
        world.orders.push(Rc::new(sized("near", 0.2, 58_500.0)));
        world.count_may_be_low = true;
        world.pass();
        list_whole(&mut world);
        run(&mut world, 60_000.0);
        assert_eq!(world.cancelled().len(), 2, "{:?}", wrote(&world));
        assert!(!world.cancelled().contains(&"near".into()));
        world.count_may_be_low = false;
        run(&mut world, 30_000.0);
        assert!(world.cancelled().contains(&"near".into()));
    }
}

// TEAL-1099: the position may have changed unseen, so the stops not replaced wait for a current list
#[test]
fn an_out_of_date_positions_list_cancels_only_the_replaced_stop() {
    for mut world in worlds() {
        world.pass();
        list_whole(&mut world);
        world.positions_stale = true;
        run(&mut world, 60_000.0);
        assert_eq!(wrote(&world), [PLACED, "cancel a"]);
        world.positions_stale = false;
        run(&mut world, 30_000.0);
        assert_eq!(wrote(&world), [PLACED, "cancel a", "cancel b"]);
        assert!(world.warnings().is_empty());
    }
}

#[test]
fn no_other_venue_gathers() {
    let mut world = World::new();
    world.exchange = "bitrue".into();
    world.set_orders(vec![sized("a", 0.5, 57_000.0), sized("b", 0.5, 57_500.0)]);
    world.pass();
    assert!(world.placed().iter().all(|(_, amount)| *amount > 0.0));
}

/// A partial stop must still be worth $10 when it fires (TEAL-1424). Both rest at the right price, so nothing moves them.
#[test]
fn a_small_part_gives_way_to_a_whole_stop_placed_first() {
    for mut world in worlds() {
        world.set_orders(vec![
            sized("a", 0.9999, 58_000.0),
            sized("b", 0.0001, 58_000.0),
        ]);
        run(&mut world, 3_000.0);
        assert_eq!(wrote(&world), [PLACED], "the parts stay until it is listed");
        list_whole(&mut world);
        world.advance(WHOLE_PENDING_MS);
        run(&mut world, 60_000.0);
        assert_eq!(wrote(&world), [PLACED, "cancel a b"]);
        assert!(world.warnings().is_empty());
    }
}

#[test]
fn a_part_worth_enough_at_the_end_of_its_range_stays() {
    // $11.60, and small beside a stop that closes the whole position by itself
    for sizes in [[0.9998, 0.0002], [1.0, 0.0002], [1.0, 0.0001]] {
        for mut world in worlds() {
            world.set_orders(vec![
                sized("a", sizes[0], 58_000.0),
                sized("b", sizes[1], 58_000.0),
            ]);
            run(&mut world, 30_000.0);
            assert!(
                !wrote(&world).iter().any(|write| write == PLACED),
                "{sizes:?}: {:?}",
                wrote(&world)
            );
        }
    }
}

/// A host that reads the orders before a first stop waits once: its read covers, or 3 s pass. A small part resting
/// on the side must not start that wait over at each pass.
#[test]
fn a_small_part_never_holds_the_whole_stop_back_on_a_host_that_reads_orders_first() {
    for covers in [true, false] {
        for maintainer in [
            MaintainerState::default(),
            MaintainerState::arriving_by_id(),
        ] {
            let [mut world, _] = worlds();
            world.maintainer = maintainer.reading_before_first_stop();
            world.set_orders(vec![
                sized("a", 0.9999, 58_000.0),
                sized("b", 0.0001, 58_000.0),
            ]);
            world.pass();
            assert!(wrote(&world).is_empty(), "the orders are read first");
            let asked = |world: &World| -> Vec<u64> {
                let reads = world.events.iter().filter_map(|event| match event {
                    Event::ReadOrders { read, .. } => Some(*read),
                    _ => None,
                });
                reads.collect()
            };
            let first = asked(&world)[0];
            if covers {
                world.orders_read = Box::new(move |read| {
                    if read == first {
                        OrdersRead::Covers
                    } else {
                        OrdersRead::Pending
                    }
                });
                run(&mut world, 500.0);
            } else {
                run(&mut world, FIRST_STOP_READ_WAIT_MS + 1_000.0);
            }
            assert_eq!(wrote(&world), [PLACED], "covers: {covers}");
            assert!(asked(&world).iter().all(|read| *read == first), "one wait");
        }
    }
}

/// No update arrives after the whole stop is sent, so the only looks at the side are those it asks for itself.
#[test]
fn a_quiet_side_looks_again_for_the_whole_stop_it_sent_beside_a_small_part() {
    for mut world in worlds() {
        world.set_orders(vec![
            sized("a", 0.9999, 58_000.0),
            sized("b", 0.0001, 58_000.0),
        ]);
        let sent_at = world.now;
        world.pass();
        assert_eq!(wrote(&world), [PLACED]);
        world.events.clear();
        world.pass();
        while wrote(&world).len() == 1 {
            let look = world.recheck().expect("another look");
            // a page looks for an unlisted stop longer than a host whose stops arrive by id
            assert!(world.now - sent_at <= UNSEEN_STOP_READ_MS + WHOLE_PENDING_MS);
            world.events.clear();
            world.advance(look);
            world.pass();
        }
        assert_eq!(wrote(&world), [PLACED, PLACED], "it never was listed");
        assert!(world.now - sent_at >= WHOLE_PENDING_MS);
    }
}

/// Each whole stop is answered with an id of its own, and listed only by [`list_at`].
fn worlds_listing_late() -> [World; 2] {
    worlds().map(|mut world| {
        world.venue = Box::new(|action, orders| match action {
            Action::PlaceStop { price, .. } => SendResult::Done {
                ids: vec![format!("{price}")],
            },
            Action::Cancel { orders: gone } => {
                orders.retain(|row| !gone.iter().any(|o| o.id == row.id));
                ok_venue(action, orders)
            }
            _ => ok_venue(action, orders),
        });
        world
    })
}

fn list_at(world: &mut World, price: f64) {
    world.orders.push(Rc::new(stop(&format!("{price}"), price)));
}

fn listed(world: &World) -> Vec<&str> {
    world.orders.iter().map(|o| o.id.as_str()).collect()
}

/// The first whole stop is on its way when the plan moves to 58,500.
fn needing_a_nearer_one() -> [World; 2] {
    worlds_listing_late().map(|mut world| {
        world.pass();
        assert_eq!(wrote(&world), [PLACED]);
        world.advance(500.0);
        world.pricing.price.set(58_500.0);
        world
    })
}

const NEARER: &str = "place 0 at 58500";

/// TEAL-1441: a nearer stop does not wait for a farther one that no list shows yet.
#[test]
fn a_nearer_stop_goes_out_beside_a_farther_one_on_its_way() {
    for mut world in needing_a_nearer_one() {
        world.pass();
        assert_eq!(wrote(&world), [PLACED, NEARER], "the old ones stay");
        run(&mut world, 3_000.0);
        assert_eq!(world.sent.len(), 2, "{:?}", wrote(&world));
        list_at(&mut world, 58_500.0);
        run(&mut world, 30_000.0);
        assert_eq!(listed(&world), ["58500"]);
        // the first one shows after all: it goes, and nothing is placed for it
        list_at(&mut world, 58_000.0);
        run(&mut world, 30_000.0);
        assert_eq!(listed(&world), ["58500"]);
        assert_eq!(world.placed().len(), 2, "{:?}", wrote(&world));
        assert!(world.warnings().is_empty());
    }
}

#[test]
fn a_farther_one_listed_first_waits_for_the_nearer_one_and_sends_none() {
    for mut world in needing_a_nearer_one() {
        world.pass();
        list_at(&mut world, 58_000.0);
        run(&mut world, 4_000.0);
        assert_eq!(listed(&world), ["58000"], "the old ones may go for it");
        list_at(&mut world, 58_500.0);
        run(&mut world, 30_000.0);
        assert_eq!(listed(&world), ["58500"]);
        assert_eq!(world.placed().len(), 2, "{:?}", wrote(&world));
    }
}

#[test]
fn a_nearer_stop_goes_out_beside_a_first_one_on_its_way() {
    for mut world in worlds_listing_late() {
        world.set_orders(Vec::new());
        world.pass();
        assert_eq!(wrote(&world), [PLACED]);
        world.advance(500.0);
        world.pricing.price.set(58_500.0);
        run(&mut world, 3_000.0);
        assert_eq!(wrote(&world), [PLACED, NEARER]);
        list_at(&mut world, 58_000.0);
        list_at(&mut world, 58_500.0);
        run(&mut world, 30_000.0);
        assert_eq!(listed(&world), ["58500"]);
        assert_eq!(world.placed().len(), 2, "{:?}", wrote(&world));
    }
}

#[test]
fn a_farther_stop_never_goes_out_beside_one_on_its_way() {
    for mut world in needing_a_nearer_one() {
        world.pricing.price.set(57_900.0);
        run(&mut world, 5_000.0);
        assert_eq!(wrote(&world), [PLACED]);
    }
}

#[test]
fn stops_on_their_way_do_not_pile_up() {
    for mut world in worlds_listing_late() {
        for step in 0..8 {
            world.pricing.price.set(58_000.0 + 100.0 * f64::from(step));
            world.pass();
            world.advance(500.0);
        }
        assert_eq!(world.placed().len(), 3, "{:?}", wrote(&world));
        assert!(world.cancelled().is_empty());
    }
}

#[test]
fn a_refused_nearer_stop_waits_as_any_refused_move() {
    for mut world in needing_a_nearer_one() {
        world.venue = Box::new(|_, _| SendResult::Failed {
            message: "no".into(),
            may_have_taken_effect: false,
            fields: Default::default(),
        });
        run(&mut world, 1_500.0);
        assert_eq!(wrote(&world), [PLACED, NEARER], "not at every look");
        assert_eq!(world.warnings().len(), 1);
        run(&mut world, 2_000.0);
        assert_eq!(wrote(&world), [PLACED, NEARER, NEARER]);
        assert_eq!(listed(&world), ["a", "b"]);
    }
}

/// Another host left two whole stops: the nearer is kept, the farther removed, and none is placed.
#[test]
fn a_new_host_keeps_the_nearer_of_two_whole_stops() {
    for mut world in worlds() {
        world.set_orders(vec![stop("1", 58_000.0), stop("2", 58_500.0)]);
        world.pricing.price.set(58_500.0);
        run(&mut world, 30_000.0);
        assert_eq!(wrote(&world), ["cancel 1"]);
    }
}

/// It may not know yet what the nearer one was placed for, so that one is loosened no sooner than any.
#[test]
fn a_new_host_holds_the_nearer_of_two_whole_stops_before_it_loosens() {
    for mut world in worlds() {
        world.set_orders(vec![stop("1", 58_000.0), stop("2", 58_500.0)]);
        run(&mut world, 14_500.0);
        assert!(world.sent.is_empty(), "{:?}", wrote(&world));
        run(&mut world, 15_000.0);
        assert_eq!(wrote(&world), ["cancel 2"]);
    }
}

/// Its wait is over by then, and the old one is still what it was sent for: no extra that settles first.
#[test]
fn an_old_whole_stop_goes_at_once_when_its_replacement_shows_late() {
    for mut world in worlds() {
        world.set_orders(vec![stop("a", 57_000.0)]);
        run(&mut world, 60_000.0);
        assert_eq!(wrote(&world), [PLACED]);
        list_whole(&mut world);
        world.pass();
        assert_eq!(wrote(&world), [PLACED, "cancel a"]);
    }
}
