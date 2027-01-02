//! Ports of `enforcedRiskAutoStop.maintainer.test.ts`. TS mocks the core's price there
//! (`autoPrice`), so these use `FixedPrice`; each test names the TS test it ports.

use super::*;
use crate::host::fixtures::*;
use crate::host::state::OWNERSHIP_GIVE_UP_MS;
use crate::host::telemetry::{RecordBody, UNPROTECTED_REPORT_AFTER_MS};
use crate::settings::MaxLoss;
use crate::types::OrderExtra;
use serde_json::{Value, json};

fn sized(id: &str, size: f64, price: f64) -> Order {
    Order {
        amount: size,
        remaining: size,
        ..stop(id, price)
    }
}

/// [`ok_venue`] whose order list shows each move, and each placed stop as `stop`, `stop-2`, …, at once
fn listing_venue() -> VenueAnswer {
    let mut placed = 0;
    Box::new(move |action, orders| {
        let (price, amount) = match action {
            Action::PlaceStop { price, amount, .. } => (price, amount),
            Action::Amend { order, price, .. } => {
                for row in orders.iter_mut().filter(|row| row.id == order.id) {
                    let price = price.unwrap_or(row.price);
                    *row = Rc::new(Order {
                        price,
                        ..(**row).clone()
                    });
                }
                return ok_venue(action, orders);
            }
            _ => return ok_venue(action, orders),
        };
        placed += 1;
        let id = if placed == 1 {
            "stop".to_owned()
        } else {
            format!("stop-{placed}")
        };
        orders.push(Rc::new(if *amount == 0.0 {
            stop(&id, *price)
        } else {
            sized(&id, *amount, *price)
        }));
        SendResult::Done { ids: vec![id] }
    })
}

fn placed_ids(world: &World) -> Vec<String> {
    world.amends().into_iter().map(|(id, _, _)| id).collect()
}

fn fail(message: &str) -> SendResult {
    SendResult::Failed {
        message: message.into(),
        may_have_taken_effect: false,
        fields: Default::default(),
    }
}

// TS: "sends every move through the binding the pass captured"
#[test]
fn moves_every_own_stop_to_the_auto_price() {
    let mut world = World::new();
    world.pass();
    assert_eq!(
        world.amends(),
        vec![
            ("a".into(), Some(58_000.0), None),
            ("b".into(), Some(58_000.0), None)
        ]
    );
}

#[test]
fn keeps_a_nearby_tighter_stop_and_moves_a_looser_one() {
    let mut world = World::new();
    world.set_orders(vec![stop("tight", 58_020.0)]);
    world.pass();
    assert!(world.sent.is_empty());

    world.set_orders(vec![stop("loose", 57_980.0)]);
    world.pass();
    assert_eq!(world.amends(), vec![("loose".into(), Some(58_000.0), None)]);
}

// TS: "places a missing whole stop through the same binding"
#[test]
fn places_a_missing_whole_stop() {
    let mut world = World::new();
    world.set_orders(Vec::new());
    world.pass();
    assert_eq!(world.placed(), vec![(58_000.0, 0.0)]);
    assert!(matches!(
        &world.sent[0],
        Action::PlaceStop { side: OrderSide::Sell, symbol, .. } if symbol == SYMBOL
    ));
}

// TS: "stops quietly when the account changes mid-pass"
#[test]
fn stops_quietly_when_the_account_changes() {
    let mut world = World::new();
    world.venue = Box::new(|_, _| SendResult::AccountChanged);
    world.pass();
    assert_eq!(world.sent.len(), 1);
    assert!(world.placed().is_empty());
    assert!(world.warnings().is_empty());
}

// TS: "re-plans before each move, so a later stop gets the price as it is then"
#[test]
fn replans_before_each_move() {
    let mut world = World::new();
    // the pass's plan and the first stop's re-plan at 58,000; the first amend moved the price
    *world.pricing.once.borrow_mut() = vec![58_000.0, 58_000.0];
    world.pricing.price.set(58_500.0);
    world.pass();
    let prices: Vec<_> = world.amends().into_iter().map(|(_, p, _)| p).collect();
    assert_eq!(prices, vec![Some(58_000.0), Some(58_500.0)]);
}

// TS: "moves only its own stop, never an untagged whole or attached one"
#[test]
fn moves_only_its_own_stop() {
    let mut world = World::new();
    let manual = untagged(stop("manual", 56_000.0));
    let attached = Order {
        id: "child".into(),
        parent_id: Some("entry".into()),
        ..manual.clone()
    };
    world.set_orders(vec![manual, attached, stop("ours", 57_000.0)]);
    world.pass();
    assert_eq!(placed_ids(&world), vec!["ours".to_owned()]);
    assert!(world.cancelled().is_empty());
}

// TS: "never moves the stop on the trader's own entry, looser or tighter than the auto price"
#[test]
fn never_moves_the_stop_on_the_traders_own_entry() {
    let mut world = World::new();
    for price in [57_000.0, 59_000.0] {
        world.set_orders(vec![entry("e1", None), leg("e1__stop_loss", "e1", price)]);
        world.pass();
    }
    assert!(!placed_ids(&world).contains(&"e1__stop_loss".to_owned()));
}

// TS: "moves the stop on an entry auto stop loss tagged"
#[test]
fn moves_the_stop_on_a_tagged_entry() {
    let mut world = World::new();
    world.set_orders(vec![
        entry("e1", Some("tsaslentryaaaaaaaaaaaa")),
        leg("e1__stop_loss", "e1", 59_000.0),
    ]);
    world.pass();
    assert_eq!(
        world.amends()[0],
        ("e1__stop_loss".into(), Some(58_000.0), None)
    );
}

// TS: "never moves or cancels the trader's standalone stop, and places auto stop loss's own beside it"
#[test]
fn places_beside_the_traders_standalone_stop() {
    let mut world = World::new();
    world.set_orders(vec![untagged(stop("mine", 57_000.0))]);
    world.pass();
    assert!(world.amends().is_empty());
    assert!(world.cancelled().is_empty());
    assert_eq!(world.placed().len(), 1);
}

// TS: "cancels the Partials beside a Full stop at its price, keeping the Full one (Sam's 0.951 BTC long)"
#[test]
fn cancels_partials_beside_the_full_stop_once_settled() {
    let mut world = World::new();
    let price = 44_538.2;
    world.pricing.price.set(price);
    world.positions = vec![long(0.951)];
    world.set_orders(vec![
        partial("p1", 0.103, price),
        partial("p2", 0.038, price),
        full("f", price),
    ]);
    world.pass();
    assert!(world.cancelled().is_empty());
    assert_eq!(world.recheck(), Some(CONSOLIDATE_SETTLE_MS));
    world.advance(3_500.0);
    world.pass();
    assert_eq!(world.cancelled(), vec!["p1".to_owned(), "p2".to_owned()]);
    assert!(world.placed().is_empty() && world.amends().is_empty());
    // a lagging frame still shows them: not cancelled twice
    world.pass();
    assert_eq!(world.cancelled().len(), 2);
}

// TS: "never cancels the Full stop itself, whatever stops sit nearer or farther" (TEAL-692 narrowed the old
// "keeps a stop nearer the market than the Full one": beside a Full stop at the auto price an own nearer Partial goes)
#[test]
fn never_cancels_the_full_stop_itself() {
    let mut world = World::new();
    world
        .state
        .set_stored_owned(&serde_json::json!({ "ids": { ACCOUNT: { "f": 1 } }, "fresh": true }));
    world.positions = vec![long(0.002)];
    world.set_orders(vec![
        full("f", 58_000.0),
        partial("near", 0.001, 59_000.0),
        partial("far", 0.001, 57_000.0),
    ]);
    world.pricing.price.set(58_000.0);
    world.pass();
    world.advance(3_500.0);
    world.pass();
    let mut cancelled = world.cancelled();
    assert!(!cancelled.contains(&"f".to_owned()));
    cancelled.sort();
    assert_eq!(cancelled, vec!["far".to_owned(), "near".to_owned()]);
}

/// A round, its settle, and the round that acts on it.
fn settled_pass(world: &mut World) {
    world.pass();
    world.advance(3_500.0);
    world.pass();
}

// TEAL-1248: a writer this host could not see maintained the account until now
#[test]
fn after_a_takeover_an_extra_stop_goes_only_once_both_lists_were_read_again() {
    let mut world = World::new();
    let covers = Rc::new(std::cell::Cell::new(false));
    let answered = covers.clone();
    world
        .state
        .set_stored_owned(&json!({ "ids": { ACCOUNT: { "f": 1 } }, "fresh": true }));
    world.orders_read = Box::new(move |_| {
        if answered.get() {
            OrdersRead::Covers
        } else {
            OrdersRead::Pending
        }
    });
    world.positions = vec![long(0.002)];
    world.set_orders(vec![
        full("f", 58_000.0),
        partial("near", 0.001, 59_000.0),
        partial("far", 0.001, 57_000.0),
    ]);
    world.maintainer.take_over(world.now, 0);
    settled_pass(&mut world);
    assert!(world.cancelled().is_empty());
    let asked =
        |event: &Event| matches!(event, Event::ReadOrders { symbol, .. } if symbol == SYMBOL);
    assert!(world.events.iter().any(asked));
    assert!(world.maintainer.awaits_orders_read());
    let late = |world: &mut World, ms| world.maintainer.late_takeover_read(world.now, ms);
    assert!(!late(&mut world, 60_000.0));
    assert!(late(&mut world, 1.0));
    assert!(!late(&mut world, 1.0), "said once");
    // the orders alone are not enough
    covers.set(true);
    settled_pass(&mut world);
    assert!(world.cancelled().is_empty());
    // nor are lists that are out of date
    world.positions_undated = 1;
    world.positions_stale = true;
    settled_pass(&mut world);
    assert!(world.cancelled().is_empty());
    world.positions_stale = false;
    settled_pass(&mut world);
    // the nearer one may be the other writer's: it stays
    assert_eq!(world.cancelled(), vec!["far".to_owned()]);
    assert!(!world.maintainer.awaits_orders_read());
    // one that came after the takeover's read goes as it always did
    world.set_orders(vec![
        full("f", 58_000.0),
        partial("near", 0.001, 59_000.0),
        partial("late", 0.001, 59_000.0),
    ]);
    settled_pass(&mut world);
    assert_eq!(world.cancelled(), vec!["far".to_owned(), "late".to_owned()]);
}

#[test]
fn after_a_takeover_a_whole_account_read_needs_no_read_of_its_own() {
    let mut world = World::new();
    world.positions = vec![long(0.002)];
    world.set_orders(vec![full("f", 58_000.0), partial("far", 0.001, 57_000.0)]);
    world.maintainer.take_over(world.now, 0);
    world.positions_undated = 1;
    // a read sent before the takeover proves nothing
    world.orders_read_at = Some(world.now);
    settled_pass(&mut world);
    assert!(world.cancelled().is_empty());
    world.orders_read_at = Some(world.now);
    settled_pass(&mut world);
    assert_eq!(world.cancelled(), vec!["far".to_owned()]);
}

// TEAL-1258: a list that names what it misses speaks only for the markets it covers
#[test]
fn after_a_takeover_only_a_newer_list_that_covers_the_market_counts() {
    const ETH: &str = "ETHUSDT";
    let mut world = World::new();
    let owned = json!({ "btcf": 1, "ethf": 1 });
    world
        .state
        .set_stored_owned(&json!({ "ids": { ACCOUNT: owned }, "fresh": true }));
    world.maintainer.take_over(world.now, 0);
    world.advance(1.0);
    world.orders_read_at = Some(world.now);
    world.positions_missed = vec![ETH.into()];
    let shown = |world: &mut World, symbol: &str, tag: &str| {
        let mut position = long(0.002);
        position.position.symbol = symbol.into();
        world.positions = vec![position];
        let of_symbol = |order: Order| Order {
            symbol: symbol.into(),
            ..order
        };
        world.market.symbol = symbol.into();
        world.set_orders(vec![
            of_symbol(full(&format!("{tag}f"), 58_000.0)),
            of_symbol(partial(&format!("{tag}near"), 0.001, 59_000.0)),
            of_symbol(partial(&format!("{tag}far"), 0.001, 57_000.0)),
        ]);
    };
    shown(&mut world, SYMBOL, "btc");
    settled_pass(&mut world);
    assert!(
        world.cancelled().is_empty(),
        "a list from before proves nothing"
    );
    world.positions_undated = 1;
    settled_pass(&mut world);
    let mut gone = vec!["btcfar".to_owned()];
    assert_eq!(world.cancelled(), gone);
    let eth_pass = |world: &mut World| {
        for _ in 0..2 {
            let (k, m) = (K.replace(SYMBOL, ETH), M.replace(SYMBOL, ETH));
            world.pass_for(ETH, PositionSide::Long, &k, &m);
            world.advance(3_500.0);
        }
    };
    shown(&mut world, ETH, "eth");
    eth_pass(&mut world);
    assert_eq!(world.cancelled(), gone, "no list since covers it");
    (world.positions_missed, world.positions_undated) = (Vec::new(), 2);
    eth_pass(&mut world);
    eth_pass(&mut world);
    // the nearer one may be the other writer's: it stays
    gone.push("ethfar".to_owned());
    assert_eq!(world.cancelled(), gone);
}

// TS: "places one Full stop where an add outgrew the Partial, never a sized stop for the added part"
#[test]
fn places_one_full_stop_and_cancels_the_partial_once_it_shows() {
    let mut world = World::new();
    world.positions = vec![long(0.002)];
    world.set_orders(vec![partial("p1", 0.001, 58_000.0)]);
    // Bybit's Set Trading Stop answers with no order id
    world.venue = Box::new(|_, _| SendResult::Done { ids: Vec::new() });
    world.pass();
    assert_eq!(world.placed(), vec![(58_000.0, 0.0)]);
    assert!(world.cancelled().is_empty());
    world.pass();
    assert_eq!(world.placed().len(), 1);
    world.set_orders(vec![
        partial("p1", 0.001, 58_000.0),
        full("venue-full", 58_000.0),
    ]);
    world.pass();
    world.advance(3_500.0);
    world.pass();
    assert_eq!(world.cancelled(), vec!["p1".to_owned()]);
    assert_eq!(world.placed().len(), 1);
}

// TS: "places the Full stop even where the Partials cover the position: one stop per side"
#[test]
fn places_the_full_stop_beside_covering_partials() {
    let mut world = World::new();
    world.positions = vec![long(0.002)];
    world.set_orders(vec![
        partial("p1", 0.001, 58_000.0),
        partial("p2", 0.001, 58_000.0),
    ]);
    world.pass();
    assert_eq!(world.placed(), vec![(58_000.0, 0.0)]);
    assert!(world.cancelled().is_empty());
}

// TS: "only re-prices the Full stop as a chase or TWAP fills, placing nothing"
#[test]
fn only_reprices_the_full_stop_as_fills_land() {
    let mut world = World::new();
    world.set_orders(vec![full("f", 57_000.0)]);
    let mut asked = Vec::new();
    for size in [0.001, 0.002, 0.003, 0.004] {
        world.positions = vec![long(size)];
        let price = 57_000.0 + size * 100_000.0;
        world.pricing.price.set(price);
        asked.push(Some(price));
        world.pass();
        world.set_orders(vec![full("f", price)]);
    }
    assert!(world.placed().is_empty() && world.cancelled().is_empty());
    let prices: Vec<_> = world.amends().into_iter().map(|(_, p, _)| p).collect();
    assert_eq!(prices, asked);
}

/// The retries asked for since the last look.
fn retries(world: &mut World) -> Vec<f64> {
    let events = std::mem::take(&mut world.events);
    events
        .into_iter()
        .filter_map(|event| match event {
            Event::RetryAfter { delay_ms, .. } => Some(delay_ms),
            _ => None,
        })
        .collect()
}

// TEAL-1049: no order waits for a move, so a failed one is tried again with no frame to bring it
#[test]
fn a_failed_move_is_retried_with_a_doubling_wait_until_it_lands() {
    let mut world = World::new();
    world.venue = Box::new(|_, _| fail("amend refused"));
    let mut waits = Vec::new();
    for _ in 0..7 {
        world.pass();
        waits.extend(retries(&mut world));
        world.advance(60_000.0);
    }
    assert_eq!(
        waits,
        vec![
            2_000.0, 4_000.0, 8_000.0, 16_000.0, 32_000.0, 60_000.0, 60_000.0
        ]
    );
    assert_eq!(world.amends().len(), 7);
    world.venue = listing_venue();
    world.pass();
    assert!(
        world
            .events
            .iter()
            .any(|e| matches!(e, Event::ClearWarning { .. }))
    );
    assert!(retries(&mut world).is_empty());
    // the next failure starts over
    world.set_orders(vec![stop("a", 57_000.0)]);
    world.venue = Box::new(|_, _| fail("amend refused"));
    world.pass();
    assert_eq!(retries(&mut world), vec![2_000.0]);
}

/// A side whose own stops fail to move until it waits a minute between tries.
fn after_failed_moves(orders: Vec<Order>, size: Option<f64>) -> World {
    let mut world = World::new();
    world.positions = size.map(long).into_iter().collect();
    world.set_orders(orders);
    world.venue = Box::new(|_, _| fail("amend refused"));
    for _ in 0..6 {
        world.pass();
        // a refused move is sent again only once its wait ends (TEAL-1176)
        world.advance(60_000.0);
    }
    assert_eq!(retries(&mut world).last(), Some(&60_000.0));
    world
}

fn cancels_retry(world: &World) -> bool {
    world
        .events
        .iter()
        .any(|e| matches!(e, Event::CancelRetry { .. }))
}

// TS (autoStopAsyncAdds): "is retried from 2 s once the old trade closed", its flat row still listed or
// nothing left on the symbol, where only the account's round can say so
#[test]
fn a_new_trade_never_waits_out_the_last_ones_failed_moves() {
    for listed in [true, false] {
        let mut world = after_failed_moves(vec![stop("a", 57_000.0)], Some(0.1));
        world.set_orders(vec![]);
        world.positions = if listed { vec![long(0.0)] } else { vec![] };
        if listed {
            world.pass();
        } else {
            world.maintainer.begin_account_round(
                &mut world.state,
                ACCOUNT,
                "bybit",
                &[],
                &[],
                true,
                &|_| true,
                true,
                false,
                false,
                &|_, _| false,
                world.now,
            );
            let events = world.maintainer.take_events();
            world.events.extend(events);
        }
        assert!(cancels_retry(&world), "listed: {listed}");
        world.positions = vec![long(0.1)];
        world.set_orders(vec![stop("n", 57_000.0)]);
        world.clear();
        world.pass();
        assert_eq!(retries(&mut world), vec![2_000.0], "listed: {listed}");
    }
}

// TS (autoStopAsyncAdds): "does so for an entry whose stop moves already failed while it rested"
#[test]
fn a_filled_entry_never_waits_out_the_moves_that_failed_while_it_rested() {
    let rows = || {
        vec![
            entry("e1", Some("tsaslentryaaaaaaaaaaaa")),
            leg("e1__stop_loss", "e1", 57_000.0),
        ]
    };
    let mut world = after_failed_moves(rows(), None);
    world.positions = vec![long(0.05)];
    world.clear();
    world.pass();
    assert!(cancels_retry(&world));
    assert_eq!(retries(&mut world), vec![2_000.0]);
}

// TS (autoStopAsyncAdds): "retries a failed move in seconds while a first stop refused waits minutes"
#[test]
fn a_landed_move_leaves_the_refused_first_stops_warning() {
    let mut world = World::new();
    world.positions = vec![long(0.1)];
    world.set_orders(vec![]);
    world.venue = Box::new(|_, _| fail("stop refused"));
    world.pass();
    world.set_orders(vec![
        entry("e1", Some("tsaslentryaaaaaaaaaaaa")),
        leg("e1__stop_loss", "e1", 57_000.0),
    ]);
    world.venue = Box::new(|_, _| fail("amend refused"));
    world.pass();
    // the move's wait ends well before the first stop's
    world.advance(4_000.0);
    world.venue = listing_venue();
    world.pass();
    let said: Vec<String> = world.warnings().into_iter().map(|w| w.text).collect();
    assert_eq!(said.len(), 3);
    assert!(said[1].contains("amend refused"));
    assert_eq!(said[2], said[0]);
}

// TS (autoStopAsyncAdds): "keeps a refused first stop warned about once the failed move lands". The refusal comes
// while the failed move is unresolved: another session moved that stop, so the pass leaves it
#[test]
fn a_refusal_beside_an_unresolved_move_keeps_its_warning_once_that_lands() {
    let mut world = World::new();
    world.exchange = "woo".into();
    world.positions = vec![long(0.1)];
    world
        .state
        .set_stored_owned(&json!({ "ids": { ACCOUNT: { "x": T0 } }, "fresh": true }));
    let moved = |price: f64| untagged(sized("x", 0.05, price));
    world.set_orders(vec![moved(57_000.0)]);
    world.venue = Box::new(|action, _| match action {
        Action::Amend { .. } => fail("amend refused"),
        _ => fail("no room"),
    });
    world.pass();
    assert!(world.warnings()[0].text.contains("amend refused"));
    world.set_orders(vec![moved(57_500.0)]);
    world.pass();
    assert_eq!(world.amends().len(), 1);
    assert_eq!(world.placed().len(), 1);
    assert!(world.warnings().last().unwrap().text.contains("no room"));
    // that stop is right now, but WOO's whole one is still missing
    world.clear();
    world.set_orders(vec![sized("y", 0.05, 58_000.0)]);
    world.pass();
    assert!(world.sent.is_empty());
    assert!(
        !world
            .events
            .iter()
            .any(|e| matches!(e, Event::ClearWarning { .. }))
    );
}

// TS (autoStopAsyncAdds): "starts over from 2 s when auto stop loss is turned off and on again before any frame"
#[test]
fn a_turn_off_no_pass_ran_in_forgets_the_wait() {
    let mut world = after_failed_moves(vec![stop("a", 57_000.0)], Some(0.1));
    world
        .maintainer
        .follow_move_retry_settings(&world.state, ACCOUNT);
    world.pass();
    assert_eq!(retries(&mut world), vec![60_000.0]); // still on: nothing to forget
    let mut off = mode();
    off.auto_stop_loss = false;
    let turned_off = AutoStopState::new(off, &Value::Null, &json!({}), &json!({}));
    world
        .maintainer
        .follow_move_retry_settings(&turned_off, ACCOUNT);
    world.pass();
    assert!(cancels_retry(&world));
    assert_eq!(retries(&mut world), vec![2_000.0]);
}

// TS (autoStopAsyncAdds): "drops the wait and the retry when auto stop loss is turned off"
#[test]
fn a_host_that_stops_maintaining_forgets_the_wait() {
    let mut world = after_failed_moves(vec![stop("a", 57_000.0)], Some(0.1));
    world
        .maintainer
        .end_unprotected_windows(ACCOUNT, WindowEnd::HandedOver, world.now);
    world.pass();
    assert!(cancels_retry(&world));
    assert_eq!(retries(&mut world), vec![2_000.0]);
}

// TS (autoStopAsyncAdds): "keeps the wait over a failure while the positions are not fully read"
#[test]
fn a_failure_with_positions_unread_keeps_the_wait() {
    let mut world = World::new();
    world.positions = vec![];
    world.set_orders(vec![
        entry("e1", Some("tsaslentryaaaaaaaaaaaa")),
        leg("e1__stop_loss", "e1", 57_000.0),
    ]);
    world.venue = Box::new(|_, _| fail("amend refused"));
    for complete in [true, true, false, true] {
        world.positions_complete = complete;
        world.pass();
        world.advance(60_000.0);
    }
    assert_eq!(
        retries(&mut world),
        vec![2_000.0, 4_000.0, 8_000.0, 16_000.0]
    );
}

// TEAL-1049: BloFin refused the side's whole stop for its slot, then the stop of an own entry cannot be moved
#[test]
fn a_move_that_fails_beside_a_held_blofin_slot_is_still_retried() {
    let mut world = World::new();
    world.exchange = "blofin".into();
    world.positions = vec![long(0.1)];
    world.set_orders(vec![]);
    world.venue = Box::new(|_, _| SendResult::Failed {
        message: "refused".into(),
        may_have_taken_effect: false,
        fields: FailureFields {
            venue_code: Some("102114".into()),
            ..Default::default()
        },
    });
    world.pass();
    assert_eq!(world.placed().len(), 1);
    assert!(world.maintainer.has_blofin_stop_slot_hold());
    // as on the web, the refusal asks for a retry too: that pass sends nothing, and ends the wait
    assert_eq!(retries(&mut world), vec![2_000.0]);
    world.pass();
    assert_eq!(world.placed().len(), 1);
    assert!(cancels_retry(&world));
    world.clear();
    world.set_orders(vec![
        entry("e1", Some("tsaslentryaaaaaaaaaaaa")),
        leg("e1__stop_loss", "e1", 57_000.0),
    ]);
    world.pass();
    assert_eq!(world.amends().len(), 1);
    assert_eq!(retries(&mut world), vec![2_000.0]);
}

// TEAL-1049: a replacement with no answer is warned about at once, and the warning stays until it shows
#[test]
fn an_unanswered_replacement_warns_until_it_shows() {
    let mut world = bitrue();
    world.venue = Box::new(|action, orders| match action {
        Action::PlaceStop { .. } => SendResult::Failed {
            message: "timed out".into(),
            may_have_taken_effect: true,
            fields: Default::default(),
        },
        other => ok_venue(other, orders),
    });
    let unanswered = messages::auto_move_failed(
        SYMBOL,
        PositionSide::Long,
        58_000.0,
        Param::reason(messages::auto_move_unanswered().into()),
    );
    let cleared = |world: &World| {
        world
            .events
            .iter()
            .any(|e| matches!(e, Event::ClearWarning { .. }))
    };
    world.pass();
    assert_eq!(world.warnings(), vec![unanswered.clone()]);
    // no frame shows it yet: nothing is sent again and the warning stays
    world.pass();
    assert_eq!(world.placed().len(), 1);
    assert_eq!(world.warnings(), vec![unanswered]);
    assert!(!cleared(&world));
    world.set_orders(vec![sized("a", 1.0, 57_000.0), sized("new", 1.0, 58_000.0)]);
    world.pass();
    assert_eq!(world.placed().len(), 1);
    assert_eq!(world.cancelled(), vec!["a".to_owned()]);
    world.set_orders(vec![sized("new", 1.0, 58_000.0)]);
    world.pass();
    assert!(cleared(&world));
}

// TS: "backs off a refused Full stop rather than resend it every pass, and keeps the warning up"
#[test]
fn backs_off_a_refused_full_stop() {
    let mut world = World::new();
    world.positions = vec![long(0.002)];
    world.set_orders(vec![partial("p1", 0.001, 58_000.0)]);
    world.venue = Box::new(|_, _| fail("full refused"));
    world.pass();
    assert_eq!(world.placed().len(), 1);
    for _ in 0..5 {
        world.pass();
    }
    assert_eq!(world.placed().len(), 1);
    assert_eq!(world.warnings().len(), 1);
    assert!(world.warnings()[0].text.contains("full refused"));
    assert!(
        !world
            .events
            .iter()
            .any(|e| matches!(e, Event::ClearWarning { .. }))
    );
    world.advance(10_500.0);
    world.pass();
    assert_eq!(world.placed().len(), 2);
}

// TS: "backs off a refused consolidating cancel and says so: the side stays over-covered"
#[test]
fn backs_off_a_refused_consolidating_cancel() {
    let mut world = World::new();
    world.positions = vec![long(0.002)];
    world.set_orders(vec![full("f", 58_000.0), partial("p1", 0.001, 58_000.0)]);
    world.venue = Box::new(|action, _| match action {
        Action::Cancel { .. } => fail("cancel refused"),
        _ => SendResult::Done { ids: Vec::new() },
    });
    world.pass();
    world.advance(3_500.0);
    world.pass();
    assert_eq!(world.cancelled().len(), 1);
    assert_eq!(world.warnings().len(), 1);
    assert!(world.warnings()[0].text.contains("cancel refused"));
    world.pass();
    assert_eq!(world.cancelled().len(), 1);
    // the first retry waits 10 s, the next twice that
    world.advance(10_500.0);
    world.pass();
    assert_eq!(world.cancelled().len(), 2);
    world.advance(10_500.0);
    world.pass();
    assert_eq!(world.cancelled().len(), 2);
    world.advance(10_000.0);
    world.pass();
    assert_eq!(world.cancelled().len(), 3);
    // the cancel lands: the warning goes
    world.venue = Box::new(ok_venue);
    world.advance(40_500.0);
    world.pass();
    assert_eq!(world.cancelled().len(), 4);
    world.set_orders(vec![full("f", 58_000.0)]);
    world.pass();
    assert!(
        world
            .events
            .iter()
            .any(|e| matches!(e, Event::ClearWarning { .. }))
    );
}

// TS: "never cancels the trader's untagged Partial beside the Full stop"
#[test]
fn never_cancels_the_traders_untagged_partial() {
    let mut world = World::new();
    world
        .state
        .set_stored_owned(&serde_json::json!({ "ids": { ACCOUNT: ["f"] }, "fresh": true }));
    world.positions = vec![long(0.002)];
    world.set_orders(vec![
        full("f", 58_000.0),
        untagged(partial("theirs", 0.001, 58_000.0)),
        partial("ours", 0.001, 58_000.0),
    ]);
    world.pass();
    world.advance(3_500.0);
    world.pass();
    assert_eq!(world.cancelled(), vec!["ours".to_owned()]);
}

// TS: "cancels Sam's untagged Partials at the Full stop's trigger, carried from the build before the record"
#[test]
fn adopts_the_older_builds_partials_at_the_full_trigger() {
    let mut world = World::new();
    let price = 44_538.2;
    world.pricing.price.set(price);
    world.positions = vec![long(0.951)];
    world.set_orders(vec![
        untagged(partial("103", 0.103, price)),
        untagged(partial("38", 0.038, price)),
        full("f", price),
    ]);
    world.pass();
    world.advance(3_500.0);
    world.pass();
    assert_eq!(world.cancelled(), vec!["103".to_owned(), "38".to_owned()]);
    assert!(world.placed().is_empty() && world.amends().is_empty());
}

// TS: "never takes over a Full stop that was in the slot when auto stop loss was turned on, nor adds a Partial"
#[test]
fn leaves_the_traders_full_slot_and_says_when_it_sits_past() {
    let mut world = World::new();
    world.state.mark_auto_stop_ownership_fresh();
    world.positions = vec![long(0.002)];
    world.set_orders(vec![full("theirs", 55_000.0)]);
    world.pass();
    // unrecorded: it may be another session's own stop, so nothing is said or placed yet
    assert!(world.warnings().is_empty() && world.placed().is_empty());
    world.advance(30_000.0);
    world.pass();
    assert!(world.amends().is_empty() && world.placed().is_empty());
    assert_eq!(
        world.warnings(),
        vec![messages::side_message(
            SYMBOL,
            PositionSide::Long,
            messages::auto_trader_full_stop_past(58_000.0)
        )]
    );
}

// TS: "places nothing beside an unrecorded whole stop until the record can be read, then gives up after 30 s"
#[test]
fn waits_out_an_unrecorded_whole_stop_then_gives_up() {
    let mut world = World::new();
    world.exchange = "mexc".into();
    world.state.set_auto_stop_owned_reader(true);
    world.state.mark_auto_stop_ownership_fresh();
    world.positions = vec![long(0.002)];
    world.set_orders(vec![untagged(stop("unknown", 57_000.0))]);
    world.pass();
    world.advance(12_000.0);
    world.pass();
    let reads = world.state.take_ownership_reads();
    assert!(!reads.is_empty());
    // the read failed (offline)
    for read in reads {
        world.state.fold_server_record(read, None);
    }
    world.advance(13_000.0);
    world.pass();
    assert!(world.placed().is_empty());
    world.advance(6_000.0);
    world.pass();
    assert_eq!(world.placed().len(), 1);
}

// TS: "waits out the give-up beside an unrecorded whole stop even with no reader"
#[test]
fn waits_out_the_give_up_with_no_reader() {
    let mut world = World::new();
    world.exchange = "mexc".into();
    world.state.mark_auto_stop_ownership_fresh();
    world.positions = vec![long(0.002)];
    world.set_orders(vec![untagged(stop("unknown", 57_000.0))]);
    world.pass();
    world.advance(25_000.0);
    world.pass();
    assert!(world.placed().is_empty());
    world.advance(6_000.0);
    world.pass();
    assert_eq!(world.placed().len(), 1);
}

// TS: "keeps its whole stop as the side stop even where the row does not read as Full: no placement loop"
#[test]
fn keeps_a_whole_stop_that_does_not_read_as_full() {
    let mut world = World::new();
    world.exchange = "mexc".into();
    world.positions = vec![long(0.002)];
    world.set_orders(vec![partial("p1", 0.002, 58_000.0)]);
    for _ in 0..3 {
        world.pass();
        world.advance(11_000.0);
    }
    assert!(world.placed().is_empty());
}

// TEAL-1175: Phemex lists a whole stop with size 0, and an untriggered sized stop with its full size
#[test]
fn phemex_keeps_its_one_whole_stop() {
    let mut world = World::new();
    world.exchange = "phemex".into();
    world.set_orders(vec![stop("whole", 58_000.0)]);
    for size in [1.0, 2.0, 0.5] {
        world.positions = vec![long(size)];
        world.pass();
        world.advance(11_000.0);
    }
    assert!(world.sent.is_empty(), "{:?}", world.sent);

    world.pricing.price.set(58_500.0);
    world.pass();
    assert_eq!(world.amends(), vec![("whole".into(), Some(58_500.0), None)]);
    assert_eq!(world.sent.len(), 1);
}

#[test]
fn phemex_leaves_the_traders_sized_stop_beside_its_whole_one() {
    let mut world = World::new();
    world.exchange = "phemex".into();
    world.set_orders(vec![
        stop("whole", 58_000.0),
        untagged(sized("trader", 1.0, 57_000.0)),
    ]);
    for _ in 0..3 {
        world.pass();
        world.advance(11_000.0);
    }
    assert!(world.sent.is_empty(), "{:?}", world.sent);
}

// TS: "grows the one stop to the position first, and cancels the fill stops once a frame shows it covering"
#[test]
fn sized_venue_grows_the_one_stop_then_cancels_fill_stops() {
    let mut world = World::new();
    world.exchange = "kraken".into();
    world.positions = vec![long(0.003)];
    world.set_orders(vec![
        sized("amain", 0.001, 58_000.0),
        sized("fill1", 0.001, 58_000.0),
        sized("fill2", 0.001, 58_000.0),
    ]);
    world.pass();
    assert_eq!(world.amends(), vec![("amain".into(), None, Some(0.003))]);
    assert!(world.cancelled().is_empty());
    world.set_orders(vec![
        sized("amain", 0.003, 58_000.0),
        sized("fill1", 0.001, 58_000.0),
        sized("fill2", 0.001, 58_000.0),
    ]);
    world.pass();
    assert!(world.cancelled().is_empty());
    world.advance(3_500.0);
    world.pass();
    assert_eq!(
        world.cancelled(),
        vec!["fill1".to_owned(), "fill2".to_owned()]
    );
    assert!(world.placed().is_empty());
}

// TS: "never cancels a fill stop while the position may still be catching up"
#[test]
fn sized_venue_waits_for_the_picture_to_settle() {
    let mut world = World::new();
    world.exchange = "kraken".into();
    world.positions = vec![long(0.002)];
    world.set_orders(vec![
        sized("amain", 0.002, 58_000.0),
        sized("fill", 0.001, 58_000.0),
    ]);
    world.pass();
    world.advance(1_000.0);
    world.positions = vec![long(0.003)];
    world.pass();
    world.advance(3_500.0);
    world.pass();
    assert!(world.cancelled().is_empty());
    assert_eq!(
        world.amends().last(),
        Some(&("amain".into(), None, Some(0.003)))
    );
}

// TS: "never cancels the trader's untagged stop, whatever its size"
#[test]
fn sized_venue_never_cancels_the_traders_stop() {
    let mut world = World::new();
    world.exchange = "kraken".into();
    world.positions = vec![long(0.003)];
    world.set_orders(vec![
        sized("amain", 0.003, 58_000.0),
        untagged(sized("theirs", 0.001, 58_000.0)),
    ]);
    world.pass();
    world.advance(3_500.0);
    world.pass();
    assert!(world.cancelled().is_empty());
}

// TS: "replaces a Hyperliquid whole stop before cancelling so its fresh cloid retains the tag"
#[test]
fn hyperliquid_replaces_before_cancelling() {
    let mut world = World::new();
    world.exchange = "hyperliquid".into();
    world.set_orders(vec![stop("a", 57_000.0)]);
    world.venue = listing_venue();
    world.pass();
    assert!(matches!(
        &world.sent[..],
        [Action::PlaceStop { price, amount, side: OrderSide::Sell, .. }, Action::Cancel { orders }]
            if *price == 58_000.0 && *amount == 0.0 && orders[0].id == "a"
    ));
    assert!(world.amends().is_empty());
}

fn bitrue() -> World {
    let mut world = World::new();
    world.exchange = "bitrue".into();
    world.positions = Vec::new();
    world.set_orders(vec![sized("a", 1.0, 57_000.0)]);
    world
}

// TS: "places the new stop before cancelling the old one"
#[test]
fn bitrue_places_before_cancelling() {
    let mut world = bitrue();
    world.venue = listing_venue();
    world.pass();
    assert!(matches!(
        &world.sent[..],
        [Action::PlaceStop { price, amount, .. }, Action::Cancel { orders }]
            if *price == 58_000.0 && *amount == 1.0 && orders[0].id == "a"
    ));
    assert!(world.amends().is_empty());
}

// TEAL-1577: an old price moves no stop on any venue, and holds up nothing else
#[test]
fn an_old_price_moves_no_stop_however_the_venue_moves_one() {
    for venue in ["bybit", "hyperliquid", "bitrue", "coinbase"] {
        let mut world = bitrue();
        world.exchange = venue.into();
        world.positions = vec![long(1.0)];
        world.venue = listing_venue();
        world.price_is_old = true;
        world.pass();
        assert!(world.sent.is_empty(), "{venue}: {:?}", world.sent);
        let waits = |event: &Event| matches!(event, Event::MoveWaitsForPrice { .. });
        assert!(world.events.iter().any(waits), "{venue}");
        assert!(
            world.warnings().is_empty(),
            "no failed move: {:?}",
            world.warnings()
        );
        world.price_is_old = false;
        world.pass();
        assert!(!world.sent.is_empty(), "{venue}");
    }
}

// TEAL-1577: a position that grew is covered at once, by stops where they rest
#[test]
fn a_stop_grows_on_an_old_price_without_moving() {
    for venue in ["cryptocom", "bitrue"] {
        let mut world = bitrue();
        world.exchange = venue.into();
        world.positions = vec![long(2.0)];
        world.venue = listing_venue();
        world.price_is_old = true;
        world.pass();
        match &world.sent[..] {
            [
                Action::Amend {
                    price: None,
                    amount: Some(amount),
                    ..
                },
            ] if venue != "bitrue" => {
                assert_eq!(*amount, 2.0);
            }
            [
                Action::PlaceStop { price, amount, .. },
                Action::Cancel { orders },
            ] if venue == "bitrue" => {
                assert_eq!((*price, *amount), (57_000.0, 2.0));
                assert_eq!(orders[0].id, "a");
            }
            other => panic!("{venue}: {other:?}"),
        }
    }
}

// TS: "keeps the old stop and warns persistently when the venue refuses a second stop"
#[test]
fn bitrue_keeps_the_old_stop_when_a_second_is_refused() {
    let mut world = bitrue();
    world.venue = Box::new(|_, _| fail("refused"));
    world.pass();
    assert!(world.cancelled().is_empty() && world.amends().is_empty());
    assert_eq!(world.warnings().len(), 1);
    assert!(world.warnings()[0].text.contains("current stop is kept"));
}

// TS: "keeps an entry's attached stop instead of using its cancel-then-place amend"
#[test]
fn bitrue_keeps_an_attached_stop() {
    let mut world = bitrue();
    world.set_orders(vec![Order {
        parent_id: Some("entry".into()),
        ..sized("a", 1.0, 57_000.0)
    }]);
    world.pass();
    assert!(world.sent.is_empty());
    assert_eq!(
        world.warnings(),
        vec![messages::auto_move_failed(
            SYMBOL,
            PositionSide::Long,
            58_000.0,
            Param::reason(messages::auto_attached_move_unsupported().into())
        )]
    );
}

// TS: "says both stops rest when the old one is not cancelled, then only retries the cancel"
#[test]
fn bitrue_says_both_stops_rest_then_retries_only_the_cancel() {
    let mut world = bitrue();
    world.positions = vec![long(1.0)];
    let failed = std::rc::Rc::new(std::cell::Cell::new(false));
    let once = failed.clone();
    let mut listing = listing_venue();
    world.venue = Box::new(move |action, orders| match action {
        Action::Cancel { .. } if !once.replace(true) => fail("cancel refused"),
        other => listing(other, orders),
    });
    world.pass();
    assert_eq!(world.placed().len(), 1);
    assert!(
        world.warnings()[0]
            .text
            .contains("could not cancel the old one")
    );
    assert!(!world.warnings()[0].text.contains("current stop is kept"));
    world.set_orders(vec![sized("a", 1.0, 57_000.0), sized("new", 1.0, 58_000.0)]);
    world.advance(MOVE_RETRY_MS);
    world.pass();
    assert_eq!(world.placed().len(), 1);
    assert_eq!(world.cancelled(), vec!["a".to_owned(), "a".to_owned()]);
}

// TS: "treats a refused cancel of a stop already gone as done"
#[test]
fn bitrue_treats_a_refused_cancel_of_a_gone_stop_as_done() {
    let mut world = bitrue();
    let mut listing = listing_venue();
    world.venue = Box::new(move |action, orders| match action {
        Action::Cancel { .. } => {
            orders.retain(|o| o.id != "a");
            fail("order not found")
        }
        other => listing(other, orders),
    });
    world.pass();
    assert_eq!(world.cancelled(), ["a"]);
    assert!(world.warnings().is_empty());
}

// TS: "backs off consecutive definite first-stop refusals, capped at three minutes"
#[test]
fn backs_off_first_stop_refusals_capped_at_three_minutes() {
    let mut world = bitrue();
    world.positions = vec![long(1.0)];
    world.set_orders(Vec::new());
    world.venue = Box::new(|_, _| fail("timeout wording, definitely refused"));
    world.pass();
    let mut attempt = world.now;
    for delay in [
        10_000.0, 20_000.0, 40_000.0, 80_000.0, 160_000.0, 180_000.0, 180_000.0,
    ] {
        let count = world.placed().len();
        assert_eq!(world.recheck(), Some(delay));
        world.now = attempt + delay - 1.0;
        world.pass();
        assert_eq!(world.placed().len(), count);
        // the pass that waits asks for the look its wait ends with (TEAL-1086)
        assert_eq!(world.recheck(), Some(1.0));
        world.now = attempt + delay;
        world.pass();
        assert_eq!(world.placed().len(), count + 1);
        attempt = world.now;
    }
}

#[test]
fn blofin_duplicate_stop_waits_for_the_order_view_to_show_the_slot_free() {
    let mut world = World::new();
    world.exchange = "blofin".into();
    world.positions = vec![long(1.0)];
    world.set_orders(vec![full("trader", 57_000.0)]);
    world.venue = Box::new(|_, _| SendResult::Failed {
        message: "TP/SL orders for the entire position are already set.".into(),
        may_have_taken_effect: false,
        fields: FailureFields {
            venue_code: Some("102114".into()),
            ..Default::default()
        },
    });
    // Let the existing ownership check settle before testing the venue refusal.
    world.pass();
    assert!(world.sent.is_empty());
    world.advance(crate::host::state::OWNERSHIP_GIVE_UP_MS + 1.0);
    world.set_orders(Vec::new());
    world.pass();
    world.advance(PUT_BACK_MS);
    world.events.clear();
    world.pass();
    assert_eq!(world.placed().len(), 1, "refused: the slot is still taken");
    // TEAL-995: the refusal backs off like any other
    assert_eq!(world.recheck(), Some(WHOLE_PENDING_MS));
    // the trader's stop shows again: nothing is sent beside it (TEAL-939)
    world.set_orders(vec![full("trader", 57_000.0)]);
    world.advance(FIRST_STOP_MAX_BACKOFF_MS * 3.0);
    world.pass();
    assert_eq!(world.sent.len(), 1);
    world.set_orders(Vec::new());
    world.pass();
    assert_eq!(world.sent.len(), 1, "its engine may be putting it back");
    world.advance(PUT_BACK_MS);
    world.pass();
    assert_eq!(world.placed().len(), 2);
}

// TEAL-969: the refused stop's blocker shows up only later, as an own whole stop; when it goes,
// a fresh view frees the slot although no relist or dated cancellation follows.
#[test]
fn blofin_duplicate_stop_resumes_after_a_kept_blocker_goes() {
    let mut world = World::new();
    world.exchange = "blofin".into();
    world.positions = vec![long(1.0)];
    world.set_orders(Vec::new());
    world.venue = Box::new(|_, _| SendResult::Failed {
        message: "TP/SL orders for the entire position are already set.".into(),
        may_have_taken_effect: false,
        fields: FailureFields {
            venue_code: Some("102114".into()),
            ..Default::default()
        },
    });
    world.pass();
    world.advance(crate::host::state::OWNERSHIP_GIVE_UP_MS + 1.0);
    world.pass();
    assert_eq!(world.placed().len(), 1);
    // an own whole stop is kept, so its passes never reach the placement wait
    world
        .state
        .set_stored_owned(&serde_json::json!({ "ids": { ACCOUNT: ["blocker"] }, "fresh": true }));
    world.set_orders(vec![full("blocker", 57_000.0)]);
    for _ in 0..4 {
        world.advance(FIRST_STOP_MAX_BACKOFF_MS);
        world.pass();
    }
    assert_eq!(world.placed().len(), 1, "the slot holds a whole stop");
    world.set_orders(Vec::new());
    world.pass();
    world.advance(PUT_BACK_MS);
    world.pass();
    assert_eq!(
        world.placed().len(),
        2,
        "the slot was seen taken, then free"
    );
}

fn blofin_refusing_duplicate_stops() -> World {
    let mut world = World::new();
    world.exchange = "blofin".into();
    world.positions = vec![long(1.0)];
    world.set_orders(Vec::new());
    world.venue = Box::new(|_, _| SendResult::Failed {
        message: "TP/SL orders for the entire position are already set.".into(),
        may_have_taken_effect: false,
        fields: FailureFields {
            venue_code: Some("102114".into()),
            ..Default::default()
        },
    });
    world.pass();
    world.advance(crate::host::state::OWNERSHIP_GIVE_UP_MS + 1.0);
    world.pass();
    assert_eq!(world.placed().len(), 1);
    world
}

/// One look of the host at the account: its round, then the side's pass where the symbol still holds something.
fn read_round(world: &mut World) {
    let symbols = world.maintainer.begin_account_round(
        &mut world.state,
        ACCOUNT,
        &world.exchange,
        &world.orders,
        &world.positions,
        true,
        &|_| world.positions_complete,
        true,
        world.orders_stale,
        world.positions_stale,
        &|_, _| false,
        world.now,
    );
    if symbols.iter().any(|symbol| symbol == SYMBOL) {
        world.pass();
    }
}

/// A protected long on a host that reads orders, its order list out of date since.
fn protected_then_stale(venue: &str) -> World {
    let mut world = World::new();
    world.exchange = venue.into();
    world.maintainer = MaintainerState::default().reading_before_first_stop();
    world.positions = vec![long(1.0)];
    read_round(&mut world);
    assert!(reads(&world).is_empty(), "{venue}: its stop is listed");
    world.orders_stale = true;
    world.positions = vec![long(2.0)];
    read_round(&mut world);
    assert!(reads(&world).is_empty(), "{venue}: more of the same trade");
    world
}

// TEAL-1011: the stop an out-of-date list shows may be the last trade's, so a new trade has the orders read at once
#[test]
fn a_new_trade_on_an_out_of_date_order_list_has_the_orders_read_at_once() {
    for venue in ["blofin", "woo", "bybit", "okx", "hyperliquid"] {
        for reopened_unseen in [false, true] {
            let mut world = protected_then_stale(venue);
            if !reopened_unseen {
                world.positions = Vec::new();
                read_round(&mut world);
                assert!(reads(&world).is_empty(), "{venue}: nothing is open");
            }
            let mut next = long(1.0);
            next.position.entry_price += 100.0;
            world.positions = vec![next];
            read_round(&mut world);
            assert_eq!(reads(&world).len(), 1, "{venue}");
            assert!(world.maintainer.awaits_orders_read());
            read_round(&mut world);
            assert_eq!(reads(&world).len(), 1, "{venue}: not on every look");
        }
    }
}

#[test]
fn a_new_trades_read_is_asked_for_three_times_at_most() {
    let ask = || {
        let mut world = protected_then_stale("bybit");
        world.positions = Vec::new();
        read_round(&mut world);
        world.positions = vec![long(1.0)];
        read_round(&mut world);
        world
    };
    let mut world = ask();
    for _ in 0..60 {
        world.advance(1_000.0);
        read_round(&mut world);
    }
    let asked = reads(&world);
    assert_eq!(asked.len(), 3);
    assert!(
        asked.iter().all(|read| *read == asked[0]),
        "one read, asked again"
    );
    assert!(!world.maintainer.awaits_orders_read());

    // a current list, a read that covers, and a venue that can prove none each end it
    type End = fn(&mut World);
    let ends: [(&str, End); 3] = [
        ("current", |world| world.orders_stale = false),
        ("covered", |world| {
            world.orders_read = Box::new(|_| OrdersRead::Covers)
        }),
        ("unprovable", |world| {
            world.orders_read = Box::new(|_| OrdersRead::Unprovable);
        }),
    ];
    for (case, end) in ends {
        let mut world = ask();
        end(&mut world);
        world.advance(5_000.0);
        read_round(&mut world);
        assert_eq!(reads(&world).len(), 1, "{case}");
        assert!(!world.maintainer.awaits_orders_read(), "{case}");
    }
}

// TEAL-1011: REST and WebSocket rows that round the entry differently move it on every view (TEAL-1063). That never
// starts the three asks over; only a proven close does, for the next trade.
#[test]
fn an_entry_that_keeps_moving_never_starts_the_asks_over() {
    // the read never lands, or the venue says once it was asked that it cannot prove one
    for (answer, most) in [(OrdersRead::Pending, 3), (OrdersRead::Unprovable, 1)] {
        let mut world = protected_then_stale("bybit");
        let asked = std::cell::RefCell::new(BTreeSet::new());
        world.orders_read = Box::new(move |read| {
            if asked.borrow_mut().insert(read) {
                OrdersRead::Pending
            } else {
                answer
            }
        });
        for trade in 1..=2 {
            let mut asked_at = Vec::new();
            for look in 0..60 {
                let mut row = long(1.0);
                row.position.entry_price += if look % 2 == 0 { 0.01 } else { 0.0 };
                world.positions = vec![row];
                let before = reads(&world).len();
                read_round(&mut world);
                asked_at.extend((before..reads(&world).len()).map(|_| world.now));
                world.advance(1_000.0);
            }
            assert_eq!(asked_at.len(), most, "{answer:?}, trade {trade}");
            assert!(asked_at.windows(2).all(|at| at[1] - at[0] >= 3_000.0));
            assert!(!world.maintainer.awaits_orders_read());
            world.positions = Vec::new();
            read_round(&mut world);
        }
    }
}

// TEAL-1011: the side alone counts, not its symbol, and its row at zero proves it closed on an incomplete list too
#[test]
fn a_close_beside_an_open_hedge_makes_only_its_own_side_a_new_trade() {
    let short = HostPosition {
        position: crate::types::Position {
            side: PositionSide::Short,
            ..long(1.0).position
        },
        liquidation_price: None,
    };
    for (complete, zero_row) in [(true, false), (true, true), (false, true), (false, false)] {
        let mut world = protected_then_stale("bybit");
        let (short_k, short_m) = (K.replace("long", "short"), M.replace("long", "short"));
        let look = |world: &mut World| {
            read_round(world);
            world.pass_on(PositionSide::Short, &short_k, &short_m);
            reads(world).len()
        };
        world.positions = vec![long(2.0), short.clone()];
        for _ in 0..20 {
            look(&mut world);
            world.advance(1_000.0);
        }
        let shorts = look(&mut world);
        assert!(shorts >= 3, "the short is a new trade itself");
        world.positions_complete = complete;
        world.positions = vec![short.clone()];
        world.positions.extend(zero_row.then(|| long(0.0)));
        assert_eq!(look(&mut world), shorts, "nothing for the short");
        world.positions = vec![long(1.0), short.clone()];
        let asked = usize::from(complete || zero_row);
        assert_eq!(
            look(&mut world),
            shorts + asked,
            "complete {complete}, zero row {zero_row}"
        );
    }
}

// TEAL-1011: BloFin said a stop rests: the orders are read at once, whether the list is out of date or not
#[test]
fn blofins_refusal_has_the_orders_read_at_once() {
    for stale in [false, true] {
        let mut world = blofin_refusing_duplicate_stops();
        world.maintainer = MaintainerState::default().reading_before_first_stop();
        // all but the read the refusal asks for: the first stop's, and the new trade's on an out-of-date list
        let covered = if stale { 2 } else { 1 };
        world.orders_read = Box::new(move |read| {
            if read <= covered {
                OrdersRead::Covers
            } else {
                OrdersRead::Pending
            }
        });
        world.orders_stale = stale;
        world.positions = vec![long(1.0)];
        read_round(&mut world);
        assert_eq!(world.placed().len(), 2, "sent and refused");
        let asked = reads(&world).len();
        assert_eq!(reads(&world).last(), Some(&(covered + 1)), "stale {stale}");
        // a list asked for before the refusal is no answer to it
        world.orders_read_at = Some(world.now - 1.0);
        world.advance(3_000.0);
        read_round(&mut world);
        assert_eq!(reads(&world).len(), asked + 1, "stale {stale}");
        world.orders_read_at = Some(world.now);
        world.advance(3_000.0);
        read_round(&mut world);
        assert_eq!(reads(&world).len(), asked + 1, "stale {stale}");
        assert!(!world.maintainer.awaits_orders_read());
    }
}

// The page asks for its own reads: only a host that reads before a first stop is told to
#[test]
fn a_host_that_reads_no_orders_is_asked_for_none() {
    let mut world = protected_then_stale("bybit");
    world.maintainer = MaintainerState::default();
    read_round(&mut world);
    assert!(reads(&world).is_empty());
}

// TEAL-995 item 2: BloFin keeps refusing while its complete relists never list the blocker.
// Relisting every 10 s used to resend at each one (31 sends in 300 s).
#[test]
fn blofin_duplicate_stop_backs_off_across_relists_that_show_no_blocker() {
    let mut world = blofin_refusing_duplicate_stops();
    let mut sent_at = vec![world.now];
    for _ in 0..30 {
        world.advance(WHOLE_PENDING_MS);
        world.orders_read_at = Some(world.now);
        let before = world.placed().len();
        world.pass();
        if world.placed().len() > before {
            sent_at.push(world.now);
        }
    }
    let gaps: Vec<f64> = sent_at.windows(2).map(|w| w[1] - w[0]).collect();
    assert!(sent_at.len() <= 6, "sent at {gaps:?}");
    assert!(sent_at.len() >= 3, "it still retries: {gaps:?}");
    assert!(
        gaps.windows(2).all(|w| w[1] >= w[0]),
        "the wait never shortens: {gaps:?}"
    );
    assert!(
        gaps.iter()
            .all(|gap| *gap <= FIRST_STOP_MAX_BACKOFF_MS + WHOLE_PENDING_MS),
        "bounded: {gaps:?}"
    );
    // the refusal and BloFin's reason stay up across every retry
    assert!(world.warnings().iter().any(|w| {
        w.text
            .contains("TP/SL orders for the entire position are already set)")
    }));
    assert!(
        !world
            .events
            .iter()
            .any(|e| matches!(e, Event::ClearWarning { .. }))
    );
    // a recheck wakes the side when its wait ends, relist or not
    assert!(world.recheck().is_some());

    // once BloFin accepts, the next unexplained refusal starts the wait afresh
    world.venue = Box::new(ok_venue);
    world.advance(FIRST_STOP_MAX_BACKOFF_MS);
    world.orders_read_at = Some(world.now);
    world.pass();
    assert_eq!(world.placed().len(), sent_at.len() + 1);
    assert!(!world.maintainer.has_blofin_stop_slot_hold());
}

// TEAL-995: a list that keeps dropping and showing the trader's order releases at once only the first time.
// TS: "believes a list that drops the order once, then waits out the growing backoff"
#[test]
fn blofin_duplicate_stop_waits_out_the_backoff_once_a_seen_free_slot_is_refuted() {
    let mut world = blofin_refusing_duplicate_stops();
    let start = world.now;
    let mut sent_at = vec![0.0];
    for second in 1..=900 {
        world.advance(1_000.0);
        // shown for two seconds in every ten
        let orders = if second % 10 < 2 {
            vec![full("trader", 57_000.0)]
        } else {
            Vec::new()
        };
        world.set_orders(orders);
        world.orders_read_at = Some(world.now);
        let before = world.placed().len();
        world.pass();
        if world.placed().len() > before {
            sent_at.push((world.now - start) / 1_000.0);
        }
    }
    let gaps: Vec<f64> = sent_at.windows(2).map(|w| w[1] - w[0]).collect();
    // the helper's refusal has served its 10 s by now, so the first send refutes nothing; the second goes out inside the
    // 20 s backoff, after the put-back wait alone, is refused, and ends the trust
    assert!(gaps[1] < 20.0, "believed at once: {gaps:?}");
    for (gap, backoff) in gaps[2..].iter().zip([40.0, 80.0, 160.0, 180.0, 180.0]) {
        // the order showing again can add to the backoff, never shorten it
        assert!(
            *gap >= backoff && *gap <= backoff + 20.0,
            "{backoff}: {gaps:?}"
        );
    }
    assert!(gaps.len() >= 7 && gaps.len() <= 9, "{gaps:?}");
    assert!(
        !world
            .events
            .iter()
            .any(|e| matches!(e, Event::ClearWarning { .. }))
    );
}

// TS retryOfflineRefusals and stopSlotHeld's `backingOff` (TEAL-1060): a refusal made with the connection
// down is tried again once on the reconnect, though the slot's freeing was refuted, and refused again it backs
// off from 10 s, still refuted. One made while connected waits its backoff out
#[test]
fn blofin_slot_refused_offline_is_tried_again_once_on_the_reconnect() {
    for offline in [true, false] {
        let mut world = blofin_refusing_duplicate_stops();
        world.reconnect(!offline, false);
        // the slot is shown taken, then free, inside each backoff: the second send refutes the list
        let refuse_after_a_flicker = |world: &mut World, wait: f64| {
            world.set_orders(vec![full("trader", 57_000.0)]);
            world.pass();
            world.set_orders(Vec::new());
            world.pass();
            world.advance(wait);
            world.orders_read_at = Some(world.now);
            world.pass();
        };
        refuse_after_a_flicker(&mut world, 11_000.0);
        refuse_after_a_flicker(&mut world, 11_000.0);
        refuse_after_a_flicker(&mut world, 11_000.0);
        let refused = world.placed().len();
        refuse_after_a_flicker(&mut world, 11_000.0);
        assert_eq!(
            world.placed().len(),
            refused,
            "refuted: it waits its backoff out"
        );

        assert_eq!(world.reconnect(true, false), offline);
        world.pass();
        assert_eq!(world.placed().len(), refused + usize::from(offline));
        if offline {
            assert_eq!(world.recheck(), Some(10_000.0), "from 10 s again");
            refuse_after_a_flicker(&mut world, 9_000.0);
            assert_eq!(world.placed().len(), refused + 1, "still refuted");
            assert!(!world.reconnect(true, false), "once");
            world.advance(1_000.0);
            world.pass();
            assert_eq!(world.placed().len(), refused + 2);
            assert_eq!(world.recheck(), Some(20_000.0));
        }
    }
}

/// BloFin refusing whole stops alone, as it does while the trader's whole take profit fills the slot.
fn refuse_whole_stops(world: &mut World) {
    world.venue = Box::new(|action, orders| match action {
        Action::PlaceStop { amount: 0.0, .. } => SendResult::Failed {
            message: "TP/SL orders for the entire position are already set.".into(),
            may_have_taken_effect: false,
            fields: FailureFields {
                venue_code: Some("102114".into()),
                ..Default::default()
            },
        },
        other => ok_venue(other, orders),
    });
}

// TEAL-995: a sized stop ends the hold and its refusal but not the slot's backoff, or each flicker of the take profit
// would start it over. TS: "sends ever fewer whole stops while the trader's whole take profit flickers…"
#[test]
fn blofin_slot_backoff_outlives_the_sized_stop_beside_a_flickering_take_profit() {
    let mut world = world_on("blofin", 0.002, Vec::new());
    refuse_whole_stops(&mut world);
    world.pass();
    let start = world.now;
    let mut sent_at = vec![0.0];
    let mut own = Vec::new();
    for second in 1..=900 {
        world.advance(1_000.0);
        let mut orders = own.clone();
        if second % 20 < 10 {
            orders.push(whole_take_profit());
        }
        world.set_orders(orders);
        world.orders_read_at = Some(world.now);
        let before = world.placed().len();
        world.pass();
        for (_, amount) in &world.placed()[before..] {
            if *amount == 0.0 {
                sent_at.push((world.now - start) / 1_000.0);
            } else {
                assert!(own.is_empty(), "one sized stop is enough");
                own.push(sized("own", *amount, 58_000.0));
            }
        }
    }
    let gaps: Vec<f64> = sent_at.windows(2).map(|w| w[1] - w[0]).collect();
    assert_eq!(own.len(), 1);
    assert!(sent_at.len() > 3 && sent_at.len() < 11, "{gaps:?}");
    assert!(
        gaps[gaps.len() - 2..]
            .iter()
            .all(|gap| *gap >= FIRST_STOP_MAX_BACKOFF_MS / 1_000.0),
        "{gaps:?}"
    );
    assert!(world.cancelled().is_empty(), "the sized stop is kept");
    assert!(world.recheck().is_some());
}

/// Refuses the next whole stop and returns the backoff it starts.
fn backoff_of_the_next_refusal(world: &mut World) -> Option<f64> {
    refuse_whole_stops(world);
    let before = world.placed().len();
    for _ in 0..30 {
        world.events.clear();
        world.pass();
        if world.placed().len() > before {
            return world.recheck();
        }
        world.advance(1_000.0);
    }
    None
}

// TEAL-995: a whole stop placed ends the slot's backoff, so the next refusal starts at 10 s, not 20 s.
#[test]
fn blofin_slot_backoff_ends_with_a_whole_stop_placed() {
    let mut world = world_on("blofin", 0.002, Vec::new());
    assert_eq!(
        backoff_of_the_next_refusal(&mut world),
        Some(WHOLE_PENDING_MS)
    );
    world.venue = Box::new(ok_venue);
    world.advance(WHOLE_PENDING_MS);
    world.orders_read_at = Some(world.now);
    world.pass();
    assert_eq!(world.placed().len(), 2);
    // it never shows, so another is sent once its wait ends
    world.advance(WHOLE_PENDING_MS);
    assert_eq!(
        backoff_of_the_next_refusal(&mut world),
        Some(WHOLE_PENDING_MS)
    );
}

// TEAL-995: a sized stop placed leaves the slot's backoff as it was, so the next refusal waits 20 s.
#[test]
fn blofin_slot_backoff_outlives_a_sized_stop_placed() {
    let mut world = world_on("blofin", 0.002, Vec::new());
    assert_eq!(
        backoff_of_the_next_refusal(&mut world),
        Some(WHOLE_PENDING_MS)
    );
    world.set_orders(vec![whole_take_profit()]);
    world.pass();
    assert_eq!(world.placed().last(), Some(&(58_000.0, 0.002)));
    // its frame comes, and the take profit goes
    world.set_orders(vec![sized("stop", 0.002, 58_000.0)]);
    world.advance(WHOLE_PENDING_MS);
    assert_eq!(
        backoff_of_the_next_refusal(&mut world),
        Some(WHOLE_PENDING_MS * 2.0)
    );
}

// TEAL-995: so does an own whole stop kept, wherever it was placed; a sized one kept does not.
#[test]
fn blofin_slot_backoff_ends_with_a_whole_stop_kept_and_not_a_sized_one() {
    for (own, backoff) in [
        (slot_stop("own", 58_000.0), WHOLE_PENDING_MS),
        (sized("own", 0.002, 58_000.0), WHOLE_PENDING_MS * 2.0),
    ] {
        let mut world = world_on("blofin", 0.002, Vec::new());
        assert_eq!(
            backoff_of_the_next_refusal(&mut world),
            Some(WHOLE_PENDING_MS)
        );
        world
            .state
            .set_stored_owned(&serde_json::json!({ "ids": { ACCOUNT: ["own"] }, "fresh": true }));
        let whole = is_full_stop(&own);
        let mut orders = vec![own];
        if !whole {
            orders.push(whole_take_profit());
        }
        world.set_orders(orders);
        world.pass();
        assert_eq!(world.placed().len(), 1, "it is kept");
        world.set_orders(Vec::new());
        assert_eq!(backoff_of_the_next_refusal(&mut world), Some(backoff));
    }
}

/// A side whose slot was refuted: the next whole stop waits out a backoff of 40 s or more.
fn blofin_refuted_world() -> World {
    let mut world = world_on("blofin", 0.002, Vec::new());
    refuse_whole_stops(&mut world);
    for _ in 0..3 {
        world.pass();
        world.set_orders(vec![slot_stop("theirs", 57_000.0)]);
        world.advance(1_000.0);
        world.pass();
        world.set_orders(Vec::new());
        world.pass();
        world.advance(PUT_BACK_MS);
        world.pass();
        world.advance(4_000.0);
    }
    let sent = world.placed().len();
    world.events.clear();
    world.pass();
    assert_eq!(world.placed().len(), sent, "held");
    assert!(world.recheck().is_some_and(|wait| wait > 20_000.0));
    world.events.clear();
    world
}

// TEAL-1063: closed and reopened between two views, so never seen flat. Its entry moved and it did not grow, which no
// add or partial close does: the new trade waits 10 s from the old one's refusal, not its backoff. No relist is needed.
#[test]
fn blofin_a_reopened_position_does_not_wait_out_the_last_trades_refusal() {
    for contracts in [0.002, 0.001] {
        let mut world = blofin_refuted_world();
        let sent = world.placed().len();
        let mut reopened = long(contracts);
        reopened.position.entry_price = 59_900.0;
        world.positions = vec![reopened];
        world.pass();
        assert_eq!(world.placed().len(), sent, "{contracts}: not at once");
        let wait = world.recheck().expect("a recheck is asked for");
        assert!(wait <= WHOLE_PENDING_MS, "{wait}");
        world.advance(wait - 1.0);
        world.pass();
        assert_eq!(world.placed().len(), sent, "{contracts}: not before");
        world.advance(1.0);
        world.events.clear();
        world.pass();
        assert_eq!(world.placed().len(), sent + 1, "{contracts}");
        assert_eq!(
            world.recheck(),
            Some(WHOLE_PENDING_MS),
            "and a refusal of its own starts at 10 s"
        );
    }
}

// An add with a partial close, an entry REST and the WebSocket round differently, and a row with no average price:
// each moves the entry at the same size, again and again.
#[test]
fn blofin_an_entry_that_keeps_moving_never_sends_sooner_than_ten_seconds_after_a_refusal() {
    let entries: [fn(i32) -> f64; 3] = [
        |update| 60_000.0 - f64::from(update),
        |update| if update % 2 == 0 { 60_000.0 } else { 60_000.01 },
        |update| if update % 2 == 0 { 60_000.0 } else { 0.0 },
    ];
    for (case, entry_at) in entries.into_iter().enumerate() {
        let mut world = blofin_refuted_world();
        let refused_at = world.now - 4_000.0;
        let mut sent_at = vec![refused_at];
        for update in 1..=60 {
            let mut moved = long(0.002);
            moved.position.entry_price = entry_at(update);
            world.positions = vec![moved];
            world.orders_read_at = Some(world.now);
            let before = world.placed().len();
            world.pass();
            if world.placed().len() > before {
                sent_at.push(world.now);
            }
            world.advance(1_000.0);
        }
        assert!(
            sent_at
                .windows(2)
                .all(|sent| sent[1] - sent[0] >= WHOLE_PENDING_MS),
            "{case}: {sent_at:?}"
        );
        assert!(sent_at.len() >= 4, "{case}: {sent_at:?}");
    }
}

// TEAL-1063: a position that grew may be an add or a larger one reopened, so it waits 10 s from the last refusal at
// most, however many fills grow it.
#[test]
fn blofin_a_position_that_grew_waits_ten_seconds_at_most() {
    let mut world = blofin_refuted_world();
    let start = world.now;
    let mut sent_at = Vec::new();
    for fill in 1..=60 {
        let mut grown = long(0.002 + 0.001 * f64::from(fill));
        grown.position.entry_price = 60_000.0 - f64::from(fill);
        world.positions = vec![grown];
        world.orders_read_at = Some(world.now);
        let before = world.placed().len();
        world.pass();
        if world.placed().len() > before {
            sent_at.push(world.now - start);
        }
        world.advance(1_000.0);
    }
    assert!(sent_at[0] <= WHOLE_PENDING_MS, "{sent_at:?}");
    assert!(
        sent_at
            .windows(2)
            .all(|sent| sent[1] - sent[0] >= WHOLE_PENDING_MS),
        "{sent_at:?}"
    );
    assert!(sent_at.len() >= 4, "{sent_at:?}");
}

// TEAL-1063: a partial close leaves the entry where it was, so it is still the trade BloFin refused.
#[test]
fn blofin_a_partial_close_keeps_the_backoff() {
    let mut world = blofin_refuted_world();
    let sent = world.placed().len();
    world.positions = vec![long(0.001)];
    for _ in 0..20 {
        world.orders_read_at = Some(world.now);
        world.pass();
        world.advance(1_000.0);
    }
    assert_eq!(world.placed().len(), sent);
}

// TEAL-1063: a position that grew may still be the trade BloFin refused, so only a relist frees its slot.
#[test]
fn blofin_a_position_that_grew_still_waits_for_a_relist() {
    let mut world = blofin_refuted_world();
    let sent = world.placed().len();
    let mut grown = long(0.004);
    grown.position.entry_price = 59_900.0;
    world.positions = vec![grown];
    for _ in 0..20 {
        world.pass();
        world.advance(1_000.0);
    }
    assert_eq!(world.placed().len(), sent);
    world.orders_read_at = Some(world.now);
    world.pass();
    assert_eq!(world.placed().len(), sent + 1);
}

// TEAL-1063: only the slot's own refusal is cut short: one for another reason since keeps its backoff.
#[test]
fn blofin_a_moved_entry_keeps_the_backoff_of_another_refusal() {
    let mut world = blofin_refuted_world();
    let sent = world.placed().len();
    world.venue = Box::new(|_, _| SendResult::Failed {
        message: "Insufficient margin.".into(),
        may_have_taken_effect: false,
        fields: FailureFields::default(),
    });
    for _ in 0..90 {
        world.orders_read_at = Some(world.now);
        world.pass();
        world.advance(1_000.0);
    }
    assert_eq!(world.placed().len(), sent + 1, "refused for margin once");
    let mut moved = long(0.002);
    moved.position.entry_price = 59_900.0;
    world.positions = vec![moved];
    for _ in 0..12 {
        world.pass();
        world.advance(1_000.0);
    }
    assert_eq!(world.placed().len(), sent + 1);
}

// TEAL-995: the slot's backoff wakes the side by itself, held or with a sized stop kept: no frame need come.
#[test]
fn blofin_slot_backoff_wakes_the_side_when_it_ends() {
    for kept in [false, true] {
        let mut world = blofin_refuted_world();
        if kept {
            world.set_orders(vec![sized("own", 0.002, 58_000.0)]);
        }
        let sent = world.placed().len();
        world.pass();
        let wait = world.recheck().expect("a recheck is asked for");
        assert!(wait <= FIRST_STOP_MAX_BACKOFF_MS);
        world.orders_read_at = Some(world.now);
        world.advance(wait - 1.0);
        world.pass();
        assert_eq!(world.placed().len(), sent, "kept {kept}: not before");
        world.advance(1.0);
        world.pass();
        assert_eq!(world.placed().len(), sent + 1, "kept {kept}: then it is");
        assert_eq!(world.placed().last(), Some(&(58_000.0, 0.0)));
        assert!(world.cancelled().is_empty());
    }
}

// TEAL-995: a cancellation dated after the refusal still releases at once, refuted or not.
#[test]
fn blofin_duplicate_stop_cancellation_skips_a_refuted_backoff() {
    let mut world = blofin_refusing_duplicate_stops();
    for _ in 0..3 {
        world.set_orders(vec![full("trader", 57_000.0)]);
        world.advance(1_000.0);
        world.pass();
        world.set_orders(Vec::new());
        for _ in 0..6 {
            world.advance(1_000.0);
            world.pass();
        }
    }
    assert_eq!(world.placed().len(), 3, "the third drop is not believed");
    let mut canceled = full("trader", 57_000.0);
    canceled.status = OrderStatus::Canceled;
    canceled.last_update = world.now;
    world.set_orders(vec![canceled]);
    world.venue = Box::new(ok_venue);
    for _ in 0..6 {
        world.pass();
        world.advance(1_000.0);
    }
    assert_eq!(world.placed().len(), 4);
}

// TEAL-995: a side that keeps its own whole stop is protected, so the refusal's warning goes.
#[test]
fn blofin_duplicate_stop_warning_clears_once_an_own_whole_stop_is_kept() {
    let mut world = blofin_refusing_duplicate_stops();
    assert!(!world.warnings().is_empty());
    world
        .state
        .set_stored_owned(&serde_json::json!({ "ids": { ACCOUNT: ["own"] }, "fresh": true }));
    world.set_orders(vec![full("own", 58_000.0)]);
    world.events.clear();
    world.pass();
    assert!(world.sent.len() == 1, "nothing sent beside the kept stop");
    assert!(
        world
            .events
            .iter()
            .any(|e| matches!(e, Event::ClearWarning { .. })),
        "{:?}",
        world.events
    );
    assert!(!world.maintainer.has_blofin_stop_slot_hold());
}

// TEAL-995 item 3: a cancelled whole stop dated after the refusal, shown while the order view is
// stale, proves nothing about the slot; the next fresh view does.
#[test]
fn blofin_duplicate_stop_ignores_a_cancellation_in_a_stale_view() {
    let mut world = blofin_refusing_duplicate_stops();
    world.advance(1_000.0);
    let mut canceled = full("trader", 57_000.0);
    canceled.status = OrderStatus::Canceled;
    canceled.last_update = world.now;
    world.set_orders(vec![canceled]);
    world.orders_stale = true;
    for _ in 0..3 {
        world.pass();
        world.advance(1_000.0);
    }
    assert_eq!(world.placed().len(), 1, "a stale view keeps the hold");
    world.orders_stale = false;
    world.venue = Box::new(ok_venue);
    world.pass();
    assert_eq!(
        world.placed().len(),
        2,
        "the fresh view shows the slot freed"
    );
}

/// One look of the host at the account: its round, then the side's pass where the symbol still holds something.
fn round_and_pass(world: &mut World) {
    if begin_round(world).iter().any(|symbol| symbol == SYMBOL) {
        world.pass();
    }
}

fn begin_round(world: &mut World) -> Vec<String> {
    world.maintainer.begin_account_round(
        &mut world.state,
        ACCOUNT,
        &world.exchange,
        &world.orders,
        &world.positions,
        true,
        &|_| world.positions_complete,
        true,
        world.orders_stale,
        world.positions_stale,
        &|_, _| false,
        world.now,
    )
}

// TEAL-992: a symbol whose own orders can't be read is still visited, so what is known of its sides is kept
// although the rest of the account's list is current and shows nothing on it.
#[test]
fn a_symbol_with_an_unreadable_order_is_not_forgotten() {
    let mut world = World::new();
    let mut round = |unread: Vec<String>| {
        world.maintainer.set_unread_symbols(ACCOUNT, unread);
        world.maintainer.begin_account_round(
            &mut world.state,
            ACCOUNT,
            &world.exchange,
            &[],
            &[],
            true,
            &|_| true,
            true,
            false,
            false,
            &|_, _| false,
            world.now,
        )
    };
    assert!(
        round(vec![SYMBOL.to_owned()])
            .iter()
            .any(|symbol| symbol == SYMBOL)
    );
    assert!(!round(Vec::new()).iter().any(|symbol| symbol == SYMBOL));
}

// TEAL-1011: BloFin's refusal says that position's slot was taken, and the slot goes with the position. An
// out-of-date order list says nothing of the next one, so its first stop is not held for it.
#[test]
fn blofin_a_new_position_gets_its_stop_at_once_on_a_stale_list() {
    // the old trade seen closed while the list is stale, and the list stale or current again when the next one opens
    for current_again in [false, true] {
        let mut world = blofin_refusing_duplicate_stops();
        world.orders_stale = true;
        world.advance(1_000.0);
        round_and_pass(&mut world);
        assert_eq!(world.placed().len(), 1, "the refused trade is held");
        world.positions = Vec::new();
        round_and_pass(&mut world);
        assert!(!world.maintainer.has_blofin_stop_slot_hold());
        world.advance(1_000.0);
        world.positions = vec![long(1.0)];
        world.orders_stale = !current_again;
        world.venue = Box::new(ok_venue);
        round_and_pass(&mut world);
        assert_eq!(world.placed().len(), 2, "current again: {current_again}");
        assert!(world.cancelled().is_empty());
    }
}

// TEAL-1011: refused on the stale list, the new position has a stop: it is looked for again, not sent again.
#[test]
fn blofin_a_new_position_refused_on_a_stale_list_waits_for_the_next_read() {
    let mut world = blofin_refusing_duplicate_stops();
    world.orders_stale = true;
    world.positions = Vec::new();
    round_and_pass(&mut world);
    world.positions = vec![long(1.0)];
    for _ in 0..30 {
        round_and_pass(&mut world);
        world.advance(10_000.0);
    }
    assert_eq!(world.placed().len(), 2, "one send, refused once");
    // the read lists the stop the venue spoke of: nothing joins it, and nothing cancels it
    world.orders_stale = false;
    world.orders_read_at = Some(world.now);
    world.set_orders(vec![full("trader", 57_000.0)]);
    round_and_pass(&mut world);
    world.advance(FIRST_STOP_MAX_BACKOFF_MS);
    round_and_pass(&mut world);
    assert_eq!(world.sent.len(), 2);
}

// TEAL-1011: a missing row on a list not proven complete ends no trade, so its refusal still stands.
#[test]
fn blofin_a_position_not_proven_closed_keeps_its_refusal_on_a_stale_list() {
    let mut world = blofin_refusing_duplicate_stops();
    world.orders_stale = true;
    world.positions_complete = false;
    world.positions = Vec::new();
    round_and_pass(&mut world);
    world.positions = vec![long(1.0)];
    round_and_pass(&mut world);
    assert_eq!(world.placed().len(), 1);
}

// TEAL-1011: a stop sent and never listed holds its side for the trade it was sent for, not for the next one. Whatever
// the venue answered, whatever the order list is, and only once the positions prove the side closed: a complete list
// without it, or its row at zero, complete or not.
#[test]
fn a_stop_never_listed_does_not_hold_the_next_trade() {
    let unanswered = |_: &Action, _: &mut Vec<Rc<Order>>| SendResult::Failed {
        message: "timeout".into(),
        may_have_taken_effect: true,
        fields: FailureFields::default(),
    };
    for exchange in ["blofin", "woo", "bybit", "okx", "hyperliquid", "coinbase"] {
        for (answered, stale) in [(true, false), (true, true), (false, false), (false, true)] {
            for (complete, zero_row) in [(true, false), (false, false), (false, true)] {
                let proven = complete || zero_row;
                let mut world = World::new();
                world.exchange = exchange.into();
                world.set_orders(Vec::new());
                if !answered {
                    world.venue = Box::new(unanswered);
                }
                round_and_pass(&mut world);
                world.advance(1_000.0);
                round_and_pass(&mut world);
                assert_eq!(world.placed().len(), 1, "{exchange}: the same trade waits");
                world.orders_stale = stale;
                world.positions = zero_row.then(|| long(0.0)).into_iter().collect();
                world.positions_complete = complete;
                round_and_pass(&mut world);
                world.advance(1_000.0);
                world.positions = vec![long(1.0)];
                round_and_pass(&mut world);
                assert_eq!(
                    world.placed().len(),
                    if proven { 2 } else { 1 },
                    "{exchange}: answered {answered}, stale {stale}, complete {complete}, zero row {zero_row}"
                );
                assert!(world.cancelled().is_empty());
            }
        }
    }
}

// TEAL-1099: an out-of-date positions list without the row, or with it at zero, closes no trade, so what the side
// waits for stands until a current one shows it closed.
#[test]
fn an_out_of_date_positions_list_ends_no_wait() {
    for exchange in ["okx", "blofin"] {
        for zero_row in [false, true] {
            for stale in [true, false] {
                let mut world = if exchange == "blofin" {
                    blofin_refusing_duplicate_stops()
                } else {
                    let mut world = World::new();
                    world.exchange = exchange.into();
                    world.set_orders(Vec::new());
                    round_and_pass(&mut world);
                    world
                };
                assert_eq!(world.placed().len(), 1, "{exchange}");
                world.advance(1_000.0);
                world.positions = zero_row.then(|| long(0.0)).into_iter().collect();
                world.positions_stale = stale;
                begin_round(&mut world);
                world.positions = vec![long(1.0)];
                world.positions_stale = false;
                round_and_pass(&mut world);
                assert_eq!(
                    world.placed().len(),
                    if stale { 1 } else { 2 },
                    "{exchange}: stale {stale}, zero row {zero_row}"
                );
            }
        }
    }
}

// TEAL-1011: the other side of a hedged symbol still open keeps the symbol visited; the closed side's wait ends all the same.
#[test]
fn a_closed_side_ends_its_wait_beside_an_open_one() {
    let mut world = World::new();
    world.set_orders(Vec::new());
    let short = || HostPosition {
        position: crate::types::Position {
            side: PositionSide::Short,
            ..long(1.0).position
        },
        liquidation_price: None,
    };
    world.positions = vec![long(1.0), short()];
    round_and_pass(&mut world);
    world.positions = vec![short()];
    round_and_pass(&mut world);
    world.advance(1_000.0);
    world.positions = vec![long(1.0), short()];
    round_and_pass(&mut world);
    assert_eq!(world.placed().len(), 2);
}

// TEAL-1011: BloFin's refusal ends with its side too, though no pass sees the side flat and the symbol still holds a
// short. The next trade's own refusal starts fresh: not refuted, and with no delay built up.
#[test]
fn blofin_a_closed_side_ends_its_refusal_beside_an_open_one() {
    let short = HostPosition {
        position: crate::types::Position {
            side: PositionSide::Short,
            ..long(1.0).position
        },
        liquidation_price: None,
    };
    for (complete, zero_row) in [(true, false), (false, true)] {
        let mut world = blofin_refusing_duplicate_stops();
        let first = world.maintainer.blofin_stop_slot_retries[M];
        // what the last trade can leave behind: a slot seen free and refused again, and a read its stop waited on
        let retry = world.maintainer.blofin_stop_slot_retries.get_mut(M);
        retry.unwrap().refuted = true;
        let read = FirstStopRead {
            since: world.now,
            read: 1,
            watch_from: world.now,
            asks: 1,
            ask_again_at: world.now,
            held_at: world.now,
            rewatched: false,
        };
        world.maintainer.first_stop_reads.insert(M.into(), read);
        world.orders_stale = true;
        world.positions = vec![short.clone()];
        world.positions.extend(zero_row.then(|| long(0.0)));
        world.positions_complete = complete;
        begin_round(&mut world);
        assert!(!world.maintainer.first_stop_waits(M));
        world.positions = vec![long(1.0), short.clone()];
        round_and_pass(&mut world);
        assert_eq!(world.placed().len(), 2, "zero row {zero_row}");
        let next = world.maintainer.blofin_stop_slot_retries[M];
        assert_eq!((next.refuted, next.delay), (false, first.delay));
        assert_eq!(world.maintainer.first_stop_refusals[M].delay, first.delay);
    }
}

// TEAL-1011: a sized stop ends BloFin's hold but not its backoff, which ends with the position all the same.
#[test]
fn blofin_a_closed_side_ends_the_backoff_a_sized_stop_outlived() {
    let mut world = blofin_refusing_duplicate_stops();
    let first = world.maintainer.blofin_stop_slot_retries[M];
    world.maintainer.blofin_stop_slot_holds.remove(M);
    world.maintainer.clear_first_stop(M);
    world.orders_stale = true;
    world.positions = Vec::new();
    begin_round(&mut world);
    world.positions = vec![long(1.0)];
    round_and_pass(&mut world);
    assert_eq!(world.placed().len(), 2);
    let next = world.maintainer.blofin_stop_slot_retries[M];
    assert_eq!((next.refuted, next.delay), (false, first.delay));
}

// TEAL-1011: a stop sent for an entry about to go is waited for, on a flat side and where its position closes meanwhile
#[test]
fn a_stop_sent_for_an_entry_is_still_waited_for_on_a_flat_side() {
    for open in [false, true] {
        let mut world = World::new();
        world.exchange = "bitrue".into();
        world.positions = open.then(|| long(1.0)).into_iter().collect();
        world.set_orders(vec![stop("loose", 57_000.0)]);
        tighten_before_an_entry(&mut world);
        assert_eq!(world.placed().len(), 1, "open: {open}");
        assert!(world.maintainer.whole_pending(K, world.now));
        world.positions = Vec::new();
        begin_round(&mut world);
        assert!(world.maintainer.whole_pending(K, world.now), "open: {open}");
    }
}

// TS: "does not loosen a stop another session has just tightened for an add it cannot see"
#[test]
fn holds_loosening_after_another_session_tightens() {
    let mut world = World::new();
    let buy_stop = |id: &str, price: f64| Order {
        side: OrderSide::Buy,
        ..stop(id, price)
    };
    world.positions = vec![HostPosition {
        position: crate::types::Position {
            side: PositionSide::Short,
            contracts: 0.022,
            notional: Some(1_057.0),
            ..long(0.022).position
        },
        liquidation_price: None,
    }];
    let (k, m) = ("short-k", "short-m");
    world.pricing.price.set(93_414.3);
    world.set_orders(vec![buy_stop("sl", 93_414.3)]);
    world.pass_on(PositionSide::Short, k, m);
    assert!(world.amends().is_empty());
    // the other session's tighten lands in this session's frame
    world.set_orders(vec![buy_stop("sl", 89_570.3)]);
    world.pass_on(PositionSide::Short, k, m);
    assert!(world.amends().is_empty());
    world.advance(14_000.0);
    world.pass_on(PositionSide::Short, k, m);
    assert!(world.amends().is_empty());
    // the window ends: the side looks again by itself and the stop goes back
    world.advance(1_500.0);
    world.pass_on(PositionSide::Short, k, m);
    assert_eq!(world.amends(), vec![("sl".into(), Some(93_414.3), None)]);
}

// TS: "holds a recent tightening, then reprices without needing another frame"
#[test]
fn holds_loosening_after_this_sessions_tighten() {
    let mut world = World::new();
    world.set_orders(vec![stop("a", 59_000.0)]);
    world.maintainer.hold_loosening(K, world.now);
    world.pass();
    assert!(world.amends().is_empty());
    assert_eq!(world.recheck(), Some(LOOSEN_HOLD_MS));
    world.advance(16_000.0);
    world.pass();
    assert_eq!(world.amends().len(), 1);
}

// TEAL-1150: no time ends it, only the proof; a nearer stop and a first one never wait for it.
#[test]
fn never_loosens_while_the_count_may_be_low() {
    let mut world = World::new();
    world.count_may_be_low = true;
    world.set_orders(vec![stop("a", 59_000.0)]);
    world.pass();
    world.advance(600_000.0);
    world.pass();
    assert!(world.amends().is_empty());
    world.count_may_be_low = false;
    world.pass();
    assert_eq!(world.amends(), vec![("a".into(), Some(58_000.0), None)]);

    let mut nearer = World::new();
    nearer.count_may_be_low = true;
    nearer.set_orders(vec![stop("a", 57_000.0)]);
    nearer.pass();
    assert_eq!(nearer.amends(), vec![("a".into(), Some(58_000.0), None)]);

    let mut bare = World::new();
    bare.count_may_be_low = true;
    bare.pass();
    assert!(!bare.sent.is_empty());
}

// TS: "sees a tighten behind a nearer stop on the side, and holds loosening for it"
#[test]
fn sees_a_tighten_behind_a_nearer_stop() {
    let mut world = World::new();
    world.pricing.price.set(57_000.0);
    world.set_orders(vec![stop("near", 59_000.0), stop("auto", 57_000.0)]);
    world.pass();
    world.clear();
    world.set_orders(vec![stop("near", 59_000.0), stop("auto", 58_000.0)]);
    world.pass();
    world.advance(14_000.0);
    world.pass();
    assert!(world.amends().is_empty());
}

// TS: "sees a replacement under a new id nearer than the side's farthest stop as a tighten"
#[test]
fn sees_a_replacement_under_a_new_id_as_a_tighten() {
    let mut world = World::new();
    world.pricing.price.set(57_000.0);
    world.set_orders(vec![stop("near", 59_000.0), stop("auto", 57_000.0)]);
    world.pass();
    world.clear();
    world.set_orders(vec![stop("near", 59_000.0), stop("replacement", 58_000.0)]);
    world.pass();
    world.advance(14_000.0);
    world.pass();
    assert!(world.amends().is_empty());
}

// TS: "does not count its own tighten: it loosens again once the side needs it, without waiting"
#[test]
fn does_not_count_its_own_tighten() {
    let mut world = World::new();
    world.pricing.price.set(57_000.0);
    world.set_orders(vec![stop("auto", 56_000.0)]);
    world.pass();
    assert_eq!(world.amends().len(), 1);
    world.set_orders(vec![stop("auto", 57_000.0)]);
    world.pricing.price.set(56_500.0);
    world.clear();
    world.pass();
    assert_eq!(world.amends(), vec![("auto".into(), Some(56_500.0), None)]);
}

// TS: "does not count a new entry's attached stop as a tighten"
#[test]
fn a_new_entrys_attached_stop_is_no_tighten() {
    let mut world = World::new();
    world.pricing.price.set(57_000.0);
    world.set_orders(vec![stop("auto", 57_000.0)]);
    world.pass();
    world.clear();
    let entry = Order {
        order_type: OrderType::Limit,
        side: OrderSide::Buy,
        reduce_only: false,
        ..stop("entry2", 60_000.0)
    };
    world.set_orders(vec![
        stop("auto", 57_000.0),
        entry,
        leg("entry2__stop_loss", "entry2", 58_000.0),
    ]);
    world.pass();
    assert!(placed_ids(&world).contains(&"entry2__stop_loss".to_owned()));
}

// TS: "still loosens a stop it first sees tighter than the price, with no tighten seen"
#[test]
fn loosens_a_stop_first_seen_tight() {
    let mut world = World::new();
    world.set_orders(vec![stop("a", 59_000.0)]);
    world.pass();
    assert_eq!(world.amends(), vec![("a".into(), Some(58_000.0), None)]);
}

// TS: the own-write window (OWN_WRITE_MS): a write this session made is its own only for 30 s
#[test]
fn own_writes_expire_after_thirty_seconds() {
    let mut maintainer = MaintainerState::default();
    maintainer.note_own_write(K, 58_000.0, T0);
    // the TS values themselves (§15): a test reading the constant cannot see it change
    assert_eq!(OWN_WRITE_MS, 30_000.0);
    assert_eq!(LOOSEN_HOLD_MS, 15_000.0);
    assert!(maintainer.is_own_write(K, 58_000.0, T0 + 29_999.0));
    assert!(!maintainer.is_own_write(K, 58_000.0, T0 + 30_000.0));
    assert!(!maintainer.is_own_write(K, 58_100.0, T0));
    maintainer.forget_side_trigger(K);
    assert!(!maintainer.is_own_write(K, 58_000.0, T0));
}

// TS: "moves its own Full stop once the record shows another session only moved it"
#[test]
fn waits_for_a_record_read_after_another_session_moves_its_stop() {
    let mut world = World::new();
    world
        .state
        .set_stored_owned(&serde_json::json!({ "ids": { ACCOUNT: { "X": T0 } }, "fresh": true }));
    world.state.set_auto_stop_owned_reader(true);
    world.positions = vec![long(0.002)];
    world.set_orders(vec![full("X", 58_000.0)]);
    world.pass();
    world.set_orders(vec![full("X", 57_000.0)]);
    world.pass();
    assert!(world.amends().is_empty());
    world.advance(5_000.0);
    world.pass();
    for read in world.state.take_ownership_reads() {
        world.state.fold_server_record(
            read,
            Some(&serde_json::json!({ "ids": { ACCOUNT: { "X": T0 } } })),
        );
    }
    world.pass();
    assert_eq!(
        world.amends().last(),
        Some(&("X".into(), Some(58_000.0), None))
    );
}

// TS: "never moves the trader's Full stop (%s) back when another session disowned the slot's id"
#[test]
fn never_moves_a_stop_another_session_disowned() {
    for at in [59_000.0, 57_000.0] {
        let mut world = World::new();
        world.state.set_stored_owned(
            &serde_json::json!({ "ids": { ACCOUNT: { "X": T0 } }, "fresh": true }),
        );
        world.state.set_auto_stop_owned_reader(true);
        world.positions = vec![long(0.002)];
        world.set_orders(vec![full("X", 58_000.0)]);
        world.pass();
        world.set_orders(vec![full("X", at)]);
        for _ in 0..6 {
            world.pass();
            for read in world.state.take_ownership_reads() {
                let stored = serde_json::json!({
                    "ids": { ACCOUNT: { "X": T0 } },
                    "disowned": { ACCOUNT: { "X": T0 + 5_000.0 } },
                });
                world.state.fold_server_record(read, Some(&stored));
            }
            world.advance(5_000.0);
        }
        assert!(world.sent.is_empty(), "{at}: {:?}", world.sent);
    }
}

// TS: "names the stop-limit when a market stop in its place would fit"
#[test]
fn names_an_own_stop_limit_a_market_stop_would_replace() {
    let mut world = World::new();
    world.set_orders(vec![Order {
        extra: Some(OrderExtra {
            stop_scope: None,
            conditional_order_price: Some(56_900.0),
            filled_in_placement_units: None,
        }),
        ..stop("sl", 57_000.0)
    }]);
    *world.pricing.answer.borrow_mut() = Some(Box::new(|_: &Book| {
        AutoStopOrRefused::None(crate::types::AutoStopNone {
            reason: AutoStopNoneReason::StopLimit,
            blocked_by: None,
            min_stop_distance_percent: None,
        })
    }));
    world.pass();
    assert!(world.sent.is_empty());
    assert_eq!(
        world.warnings(),
        vec![messages::auto_stop_limit_cancel(SYMBOL, PositionSide::Long)]
    );
}

// TS: "never tells a trade past its max loss to cancel its stop-limit"
#[test]
fn never_names_the_stop_limit_of_a_trade_past_its_max_loss() {
    let mut world = World::new();
    world.set_orders(vec![Order {
        extra: Some(OrderExtra {
            stop_scope: None,
            conditional_order_price: Some(56_900.0),
            filled_in_placement_units: None,
        }),
        ..stop("sl", 57_000.0)
    }]);
    *world.pricing.answer.borrow_mut() = Some(Box::new(|_: &Book| {
        AutoStopOrRefused::None(crate::types::AutoStopNone {
            reason: AutoStopNoneReason::PastMaxLoss,
            blocked_by: None,
            min_stop_distance_percent: None,
        })
    }));
    world.pass();
    // TS: "auto stop loss wording when no stop fits (TEAL-600)": the side has a stop, so it is kept
    assert_eq!(
        world.warnings(),
        vec![messages::side_message(
            SYMBOL,
            PositionSide::Long,
            messages::auto_no_stop()
        )]
    );
}

// TS (exclusion tests): "never says the current stop is kept when the side has none"
#[test]
fn no_fit_wording_without_a_stop() {
    let mut world = World::new();
    world.set_orders(Vec::new());
    *world.pricing.answer.borrow_mut() = Some(Box::new(|_: &Book| {
        AutoStopOrRefused::None(crate::types::AutoStopNone {
            reason: AutoStopNoneReason::NoFit,
            blocked_by: None,
            min_stop_distance_percent: None,
        })
    }));
    world.pass();
    assert_eq!(
        world.warnings(),
        vec![messages::side_message(
            SYMBOL,
            PositionSide::Long,
            messages::auto_no_stop_none()
        )]
    );
}

// TS (exclusion tests): "keeps the trader's stop untouched, even after the price recovers inside the max loss"
#[test]
fn an_excluded_side_is_untouched_until_seen_flat() {
    let mut world = World::new();
    world
        .state
        .set_auto_stop_exclusions(&[crate::host::state::SideRef {
            account: ACCOUNT.into(),
            symbol: SYMBOL.into(),
            side: PositionSide::Long,
        }]);
    world.pass();
    assert!(world.sent.is_empty());
    // TS: "keeps its mark while the position read is unknown"
    world.positions_complete = false;
    world.positions = Vec::new();
    world.pass();
    assert!(
        world
            .state
            .is_auto_stop_excluded(ACCOUNT, SYMBOL, PositionSide::Long)
    );
    // TS: "is forgotten once flat, and the next trade on that market gets the auto stop"
    world.positions_complete = true;
    world.pass();
    assert!(
        !world
            .state
            .is_auto_stop_excluded(ACCOUNT, SYMBOL, PositionSide::Long)
    );
    world.positions = vec![long(1.0)];
    world.pass();
    assert!(!world.amends().is_empty());
}

// TEAL-1099: a side missing from an out-of-date positions list, or shown at zero there, may still be open, however
// long that lasts. Its exclusion, judged or pending, ends on the first current list without it
#[test]
fn an_out_of_date_positions_list_never_ends_an_exclusion() {
    for mark in ["pending", "excluded"] {
        for rows in [vec![], vec![long(0.0)]] {
            let mut world = World::new();
            if mark == "pending" {
                let pending = json!({ACCOUNT: {SYMBOL: {"long": "pending"}}});
                world.state.set_auto_stop_excluded(&pending);
            } else {
                world
                    .state
                    .set_auto_stop_exclusions(&[crate::host::state::SideRef {
                        account: ACCOUNT.into(),
                        symbol: SYMBOL.into(),
                        side: PositionSide::Long,
                    }]);
            }
            let left_alone = |world: &World| {
                let (state, side) = (&world.state, PositionSide::Long);
                state.is_auto_stop_excluded(ACCOUNT, SYMBOL, side)
                    || state.is_auto_stop_exclusion_pending(ACCOUNT, SYMBOL, side)
            };
            world.positions = rows;
            world.positions_stale = true;
            for _ in 0..3 {
                world.pass();
                assert!(left_alone(&world), "{mark}");
                world.advance(60_000.0);
            }
            world.positions_stale = false;
            world.pass();
            assert!(!left_alone(&world), "{mark}");
        }
    }
}

// TS: "does no maintenance or tightening with auto SL off"
#[test]
fn does_nothing_with_auto_stop_loss_off() {
    let mut world = World::new();
    world.state.mode.auto_stop_loss = false;
    world.pass();
    assert!(world.sent.is_empty());
}

// TS (TEAL-647): "a client on a stale revision never writes"
#[test]
fn sends_nothing_while_settings_are_not_current() {
    let mut world = World::new();
    world.settings_current = false;
    world.pass();
    assert!(world.sent.is_empty());
}

fn notices(world: &World) -> Vec<(f64, String)> {
    world
        .events
        .iter()
        .filter_map(|event| match event {
            Event::NearLiquidation {
                committed_loss,
                currency,
                ..
            } => Some((*committed_loss, currency.clone())),
            _ => None,
        })
        .collect()
}

fn clamped_world() -> World {
    let world = World::new();
    world.pricing.clamped.set(true);
    world.pricing.committed_loss.set(Some(87.5));
    world
}

// TS: "tells the side once it rests there, with what it risks, and raises no warning"
#[test]
fn tells_a_near_liquidation_clamp_once_it_rests_there() {
    let mut world = clamped_world();
    // the stops still rest at the old price: the risk is not yet what the venue holds
    world.pass();
    assert!(notices(&world).is_empty());
    world.set_orders(vec![stop("a", 58_000.0)]);
    for _ in 0..3 {
        world.pass();
    }
    let currency =
        crate::currency::risk_currency_of(&book(&[], MaxLoss::Amount { value: 100.0 }).ctx);
    assert_eq!(notices(&world), vec![(87.5, currency)]);
    assert!(world.warnings().is_empty());
}

// TS: "tells the next position on the side again once the side was seen flat"
#[test]
fn tells_the_next_position_again_after_flat() {
    let mut world = clamped_world();
    world.set_orders(vec![stop("a", 58_000.0)]);
    world.pass();
    assert_eq!(notices(&world).len(), 1);
    world.positions = Vec::new();
    world.set_orders(Vec::new());
    world.pass();
    world.positions = vec![long(1.0)];
    world.set_orders(vec![stop("a", 58_000.0)]);
    world.pass();
    assert_eq!(notices(&world).len(), 2);
}

fn view_of<'a>(
    exchange_name: &'a str,
    market: &'a Market,
    remaining_native: &'a dyn Fn(&Order) -> Option<f64>,
) -> StoreView<'a> {
    StoreView {
        exchange_name,
        orders: &[],
        positions: &[],
        positions_loaded: true,
        balance_loaded: true,
        positions_cover: &|_| true,
        positions_requested_at: None,
        positions_undated: 0,
        private_live: true,
        orders_loaded: true,
        orders_list_read: true,
        orders_stale: false,
        positions_stale: false,
        account_orders_read_at: None,
        orders_read: &|_| OrdersRead::Pending,
        market: Some(market),
        amount_limits: AmountLimits::default(),
        live_book: None,
        remaining_native,
        count_may_be_low: false,
        price_is_old: false,
    }
}

// TS: placementAmountOf — the native total an amend sends, None where the fills are unknown
#[test]
fn converts_a_placement_amount() {
    let market = market();
    let order = sized("a", 2.0, 58_000.0);
    let none = |_: &Order| None;
    let amount = |order: &Order, native: &dyn Fn(&Order) -> Option<f64>, size: f64| {
        placement_amount_of(&view_of("bybit", &market, native), order, size)
    };
    assert_eq!(amount(&order, &none, 3.0), Some(3.0));
    // the row's own unit never scales it (TEAL-866): this sent 1.5
    let four = |_: &Order| Some(4.0);
    assert_eq!(amount(&order, &four, 3.0), Some(3.0));
    assert_eq!(amount(&order, &four, f64::NAN), None);
    assert_eq!(amount(&order, &four, -1.0), None);
    // inverse rows: amount and filled native, remaining in coin
    let inverse = Order {
        amount: 13.0,
        filled: 3.0,
        remaining: 0.0002,
        ..order
    };
    let ten = |_: &Order| Some(10.0);
    assert_eq!(amount(&inverse, &ten, 2.0), Some(5.0));
    // 12 contracts of 10 coins, 11 filled, no native fills: amount less leaves would mix the two (TEAL-1161)
    let coins = Order {
        amount: 120.0,
        filled: 110.0,
        remaining: 10.0,
        ..inverse
    };
    let one = |_: &Order| Some(1.0);
    assert_eq!(amount(&coins, &one, 2.0), None);
}

// TEAL-866: KuCoin Futures rows keep base amounts, but its replacement takes total contracts
#[test]
fn a_kucoin_resize_is_total_contracts_with_the_filled_ones() {
    let market = market();
    let ten = |_: &Order| Some(10.0);
    let view = view_of("kucoin", &market, &ten);
    let order = |filled_in_placement_units| Order {
        amount: 0.012,
        filled: 0.002,
        extra: Some(OrderExtra {
            filled_in_placement_units,
            ..OrderExtra::default()
        }),
        ..sized("k", 0.01, 58_000.0)
    };
    assert_eq!(
        placement_amount_of(&view, &order(Some(2.0)), 2.0),
        Some(4.0)
    );
    assert_eq!(placement_amount_of(&view, &order(None), 2.0), None);
}

/// How a venue's engine writes a stop row of 13 native units, 3 of them filled.
#[derive(Clone, Copy, PartialEq)]
enum Row {
    /// One unit throughout, no native fields.
    Plain,
    /// One unit, native leaves beside it.
    Leaves,
    /// One unit, native leaves and fills beside it.
    Both,
    /// Base amounts at 0.01 a contract, native leaves and fills beside them.
    Base,
}

/// Every venue whose auto stop is sized.
const SIZED_ROWS: [(&str, Row); 24] = [
    ("bybitspot", Row::Plain),
    ("hyperliquidspot", Row::Plain),
    ("kucoinspot", Row::Plain),
    ("backpack", Row::Plain),
    ("binanceoptions", Row::Plain),
    ("binancespot", Row::Plain),
    ("weex", Row::Plain),
    ("coinbase", Row::Base),
    ("cryptocom", Row::Plain),
    ("derive", Row::Plain),
    ("grvt", Row::Plain),
    ("bingxspot", Row::Plain),
    ("bitrue", Row::Both),
    ("lighter", Row::Leaves),
    ("lighter-robinhood", Row::Leaves),
    ("coinbasespot", Row::Both),
    ("okxspot", Row::Leaves),
    ("okxdemospot", Row::Leaves),
    ("txflow", Row::Plain),
    ("apexomni", Row::Plain),
    ("kraken", Row::Plain),
    ("krakenspot", Row::Plain),
    ("paradex", Row::Plain),
    ("polymarket", Row::Plain),
];

/// A long of 20 native units under one auto stop that leaves 10 working, as the port reads it.
fn resize_world(venue: &str, row: Row, filled: f64) -> World {
    let unit = if row == Row::Base { 0.01 } else { 1.0 };
    let mut world = World::new();
    world.exchange = venue.into();
    world.market.contract_size = Some(unit);
    world.positions = vec![long(20.0 * unit)];
    let mut stop = sized("s", 10.0 * unit, 58_000.0);
    stop.filled = filled * unit;
    stop.amount = (10.0 + filled) * unit;
    if matches!(row, Row::Both | Row::Base) {
        stop.extra = Some(OrderExtra {
            filled_in_placement_units: Some(filled),
            ..OrderExtra::default()
        });
    }
    if row != Row::Plain {
        world.native.insert("s".into(), 10.0);
    }
    world.set_orders(vec![stop]);
    world
}

#[test]
fn the_resize_table_names_every_sized_venue() {
    let sized: Vec<&str> = crate::venues::KNOWN_VENUES
        .into_iter()
        .filter(|venue| {
            matches!(
                auto_stop_venue_support(venue),
                AutoStopVenueSupport::Supported {
                    stop: AutoStopKind::Sized,
                    ..
                }
            )
        })
        .collect();
    let mut tabled: Vec<&str> = SIZED_ROWS.iter().map(|(venue, _)| *venue).collect();
    let mut expected = sized;
    tabled.sort_unstable();
    expected.sort_unstable();
    assert_eq!(tabled, expected);
}

// TEAL-866: an amend's amount is the new native total, so the fills are added to the size wanted
#[test]
fn every_sized_venue_resizes_by_native_total() {
    let mut wrong = Vec::new();
    for (venue, row) in SIZED_ROWS {
        for filled in [0.0, 3.0] {
            let mut world = resize_world(venue, row, filled);
            world.pass();
            let (got, want) = if cannot_amend_stops(venue) {
                // Coinbase refuses every amend: one more stop for the size missing (TEAL-1103)
                assert!(world.amends().is_empty(), "{venue}");
                (world.placed(), vec![(58_000.0, 10.0)])
            } else if places_before_cancel(venue) {
                // Bitrue places a new stop of the wanted size instead, so its fills do not count
                (world.placed(), vec![(58_000.0, 20.0)])
            } else {
                let amends = world.amends();
                let resized = amends
                    .iter()
                    .all(|(id, price, _)| id == "s" && price.is_none());
                assert!(resized, "{venue}: {amends:?}");
                let totals = amends.into_iter();
                let totals = totals.map(|(_, _, amount)| (58_000.0, amount.unwrap_or(f64::NAN)));
                (totals.collect(), vec![(58_000.0, 20.0 + filled)])
            };
            if got != want {
                wrong.push(format!("{venue}, {filled} filled: {got:?}, not {want:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_resize_with_unreadable_fills_is_not_sent() {
    // base fills with no native count, and a fill the venue sent as no number
    for (row, filled) in [(Row::Base, 3.0), (Row::Plain, f64::NAN)] {
        // a venue that amends: Coinbase, here before, now places another stop instead (TEAL-1103)
        let mut world = resize_world("cryptocom", row, filled);
        let mut stop = (*world.orders[0]).clone();
        stop.extra = None;
        world.set_orders(vec![stop]);
        world.pass();
        assert!(world.sent.is_empty());
        assert_eq!(world.warnings().len(), 1);
    }
}

// TS: samePrice / loosens
#[test]
fn compares_prices_within_half_a_tick() {
    let market = market();
    assert!(same_price(Some(58_000.04), 58_000.0, &market));
    assert!(!same_price(Some(58_000.06), 58_000.0, &market));
    assert!(!same_price(None, 58_000.0, &market));
    assert!(loosens(PositionSide::Long, Some(58_000.0), 57_000.0));
    assert!(!loosens(PositionSide::Long, Some(58_000.0), 59_000.0));
    assert!(loosens(PositionSide::Short, Some(58_000.0), 59_000.0));
    assert!(!loosens(PositionSide::Long, None, 57_000.0));
}

// TS tightenAutoStop: only ever tightens, and only its own stops
#[test]
fn a_tighten_moves_only_looser_own_stops() {
    let mut world = World::new();
    world.set_orders(vec![
        stop("loose", 57_000.0),
        stop("tight", 59_000.0),
        stop("at", 58_000.0),
    ]);
    let book = book(&world.orders, MaxLoss::Amount { value: 100.0 });
    let remaining_native = |_: &Order| None;
    let view = StoreView {
        exchange_name: "bybit",
        orders: &world.orders,
        positions: &world.positions,
        positions_loaded: true,
        balance_loaded: true,
        positions_cover: &|_| true,
        positions_requested_at: None,
        positions_undated: 0,
        private_live: true,
        orders_loaded: true,
        orders_list_read: true,
        orders_stale: false,
        positions_stale: false,
        account_orders_read_at: None,
        orders_read: &|_| OrdersRead::Pending,
        market: Some(&world.market),
        amount_limits: AmountLimits::default(),
        live_book: Some(&book),
        remaining_native: &remaining_native,
        count_may_be_low: false,
        price_is_old: false,
    };
    let legs = [Leg {
        price: 60_000.0,
        native_size: 0.001,
        market_filled: true,
        trigger: None,
    }];
    let plan = plan_side(
        &world.pricing,
        &mut world.state,
        ACCOUNT,
        &view,
        SYMBOL,
        PositionSide::Long,
        Some(&legs),
        T0,
    )
    .unwrap();
    let ids: Vec<_> = tighten_targets(&plan, 58_000.0, PositionSide::Long)
        .iter()
        .map(|o| o.id.clone())
        .collect();
    assert_eq!(ids, vec!["loose".to_owned()]);
    assert!(!tighten_lacks_full(Some(&plan)));
}

// TEAL-1099: an own leg is still known as ours after a list that is out of date missed its position
#[test]
fn an_out_of_date_positions_list_never_ends_a_side_seen_open() {
    let mut world = World::new();
    world.pass();
    *world.pricing.answer.borrow_mut() = Some(Box::new(|_: &Book| {
        AutoStopOrRefused::None(crate::types::AutoStopNone {
            reason: AutoStopNoneReason::Flat,
            blocked_by: None,
            min_stop_distance_percent: None,
        })
    }));
    world.positions = Vec::new();
    for stale in [true, false] {
        world.positions_stale = stale;
        world.pass();
        let seen = &world.maintainer.sides_seen_open;
        assert_eq!(seen.is_empty(), !stale, "stale: {stale}");
    }
}

// TS: forgetSideTrigger on a flat side ("nothing on the side: its next trade starts with no memory of this
// one's stop"): a tighten seen before the side went flat holds nothing on the next trade
#[test]
fn forgets_the_side_triggers_once_flat() {
    let mut world = World::new();
    world.pricing.price.set(57_000.0);
    world.set_orders(vec![stop("auto", 57_000.0)]);
    world.pass();
    world.set_orders(vec![stop("auto", 58_000.0)]);
    world.pass();
    assert!(world.amends().is_empty());
    *world.pricing.answer.borrow_mut() = Some(Box::new(|_: &Book| {
        AutoStopOrRefused::None(crate::types::AutoStopNone {
            reason: AutoStopNoneReason::Flat,
            blocked_by: None,
            min_stop_distance_percent: None,
        })
    }));
    world.pass();
    *world.pricing.answer.borrow_mut() = None;
    world.pass();
    assert_eq!(world.amends(), vec![("auto".into(), Some(57_000.0), None)]);
}

// TEAL-835 (Codex r3 2, #4417): after an unknown placement, TS takes an untagged stop at the sent
// price as the one it sent and owns it. A maintainer arriving by id never does, so the trader's
// stop is not moved when the plan moves.
#[test]
fn arriving_by_id_never_owns_a_stop_at_the_sent_price() {
    let moved = |maintainer: MaintainerState| {
        let mut world = World::new();
        world.maintainer = maintainer;
        world.state.mark_auto_stop_ownership_fresh();
        world.set_orders(Vec::new());
        world.venue = Box::new(|action, _| match action {
            Action::PlaceStop { .. } => SendResult::Failed {
                message: "timed out".into(),
                may_have_taken_effect: true,
                fields: Default::default(),
            },
            _ => SendResult::Done { ids: Vec::new() },
        });
        world.pass();
        assert_eq!(world.placed(), vec![(58_000.0, 0.0)]);
        world.set_orders(vec![full("trader", 58_000.0)]);
        world.pass();
        let trader = world.orders[0].clone();
        let owned = world
            .state
            .owns_auto_stop(&trader, &world.orders, ACCOUNT, world.now);
        world.advance(60_000.0);
        world.pricing.price.set(58_500.0);
        world.pass();
        (owned, placed_ids(&world))
    };
    assert_eq!(
        moved(MaintainerState::default()),
        (true, vec!["trader".to_owned()]),
        "control: TS owns it by its price and moves it"
    );
    let (owned, amended) = moved(MaintainerState::arriving_by_id());
    assert!(!owned);
    assert!(amended.is_empty(), "{amended:?}");
}

/// Hyperliquid answers a whole stop with its client id and lists it under another (TEAL-1124).
/// Seconds until the hosted maintainer next writes, once that stop is listed.
fn seconds_to_next_write(answered: &'static str, after: impl Fn(&mut World)) -> Option<u32> {
    let mut world = World::new();
    world.exchange = "hyperliquid".into();
    world.maintainer = MaintainerState::arriving_by_id();
    world.state.mark_auto_stop_ownership_fresh();
    world.set_orders(Vec::new());
    world.venue = Box::new(move |action, _| SendResult::Done {
        ids: match action {
            Action::PlaceStop { .. } => vec![answered.into()],
            _ => Vec::new(),
        },
    });
    world.pass();
    assert_eq!(writes(&world), ["place"]);
    world.set_orders(vec![listed("50", LISTED_CLIENT_ID)]);
    world.pass();
    world.clear();
    after(&mut world);
    (0..=12).find(|_| {
        world.pass();
        world.advance(1_000.0);
        !world.sent.is_empty()
    })
}
const LISTED_CLIENT_ID: &str = "0x74736173aaaaaaaaaaaaaaaaaaaaaaaa";
fn listed(id: &str, client_order_id: &str) -> Order {
    Order {
        client_order_id: Some(client_order_id.into()),
        ..full(id, 58_000.0)
    }
}

#[test]
fn a_stop_answered_with_its_client_id_is_recognised_once_listed() {
    let second = "0x74736173bbbbbbbbbbbbbbbbbbbbbbbb";
    let waits = |answered| {
        [
            // the trader cancelled it, so the side needs a new one
            seconds_to_next_write(answered, |world| world.set_orders(Vec::new())),
            // a second own stop beside it is an extra to cancel
            seconds_to_next_write(answered, |world| {
                world.set_orders(vec![listed("50", LISTED_CLIENT_ID), listed("51", second)]);
            }),
            seconds_to_next_write(answered, |world| world.pricing.price.set(58_500.0)),
        ]
    };
    assert_eq!(waits(LISTED_CLIENT_ID), waits("50"));
    assert_eq!(waits("50"), [Some(0), Some(3), Some(0)]);
}

fn writes(world: &World) -> Vec<&'static str> {
    world
        .sent
        .iter()
        .map(|action| match action {
            Action::PlaceStop { .. } => "place",
            Action::Cancel { .. } => "cancel",
            Action::Amend { .. } => "amend",
            Action::Pause { .. } | Action::ReadOrders { .. } | Action::ReadPosition { .. } => {
                "wait"
            }
        })
        .collect()
}

/// Hyperliquid's whole stop or Bitrue's sized one, `old` at 57,000 with the auto price at 58,000.
fn replacing(exchange: &str, maintainer: MaintainerState) -> World {
    let mut world = World::new();
    world.exchange = exchange.into();
    world.maintainer = maintainer;
    world.set_orders(vec![on(exchange, "old", 57_000.0)]);
    world
}

fn on(exchange: &str, id: &str, at: f64) -> Order {
    if exchange == "bitrue" {
        sized(id, 1.0, at)
    } else {
        stop(id, at)
    }
}

/// Every host on both venues that place a stop before cancelling the old one.
fn replacing_worlds() -> Vec<(&'static str, bool, World)> {
    ["hyperliquid", "bitrue"]
        .into_iter()
        .flat_map(|exchange| {
            [
                (
                    exchange,
                    false,
                    replacing(exchange, MaintainerState::default()),
                ),
                (exchange, true, replacing(exchange, resident())),
            ]
        })
        .collect()
}

// TEAL-1087: an accepted answer does not prove the new stop rests, so the old one goes only once the
// order list shows it, on a page and on the resident alike
#[test]
fn the_old_stop_goes_only_once_the_new_one_shows() {
    for (exchange, resident, mut world) in replacing_worlds() {
        world.pass();
        assert_eq!(writes(&world), ["place"], "{exchange} {resident}");
        world.advance(1_000.0);
        world.pass();
        assert_eq!(
            writes(&world),
            ["place"],
            "{exchange} {resident}: not shown"
        );
        // listed under another id, as Hyperliquid lists what it answered with a client id
        let shown = Order {
            client_order_id: Some("stop".into()),
            ..on(exchange, "venue-id", 58_000.0)
        };
        world.set_orders(vec![on(exchange, "old", 57_000.0), shown]);
        if resident {
            world.orders_stale = true;
            world.pass();
            assert_eq!(
                writes(&world),
                ["place"],
                "an out-of-date list proves nothing"
            );
            world.orders_stale = false;
        }
        world.pass();
        assert_eq!(writes(&world), ["place", "cancel"], "{exchange} {resident}");
        assert_eq!(world.cancelled(), ["old"]);
        assert!(world.warnings().is_empty());
    }
}

// not shown in time: the old stop stays, one warning, nothing more for that price; a late one still settles it
#[test]
fn a_replacement_that_never_shows_keeps_the_old_stop_and_warns_once() {
    for (exchange, resident, mut world) in replacing_worlds() {
        world.pass();
        world.advance(WHOLE_PENDING_MS + 100.0);
        world.orders_stale = true;
        world.pass();
        assert!(world.warnings().is_empty(), "the list may only be behind");
        world.orders_stale = false;
        for _ in 0..5 {
            world.pass();
            world.advance(WHOLE_PENDING_MS + 100.0);
        }
        assert_eq!(writes(&world), ["place"], "{exchange} {resident}");
        let said = messages::auto_stop_past(SYMBOL, PositionSide::Long, 58_000.0);
        assert_eq!(world.warnings(), [said], "{exchange} {resident}");

        world.set_orders(vec![
            on(exchange, "old", 57_000.0),
            on(exchange, "stop", 58_000.0),
        ]);
        world.pass();
        assert_eq!(world.cancelled(), ["old"], "{exchange} {resident}");
        world.set_orders(vec![on(exchange, "stop", 58_000.0)]);
        world.pass();
        assert!(
            world
                .events
                .iter()
                .any(|e| matches!(e, Event::ClearWarning { .. }))
        );
    }
}

#[test]
fn at_most_three_replacements_of_one_stop_go_unseen() {
    for (exchange, resident, mut world) in replacing_worlds() {
        for price in [58_000.0, 58_100.0, 58_200.0, 58_300.0, 58_400.0] {
            world.pricing.price.set(price);
            world.pass();
            world.advance(WHOLE_PENDING_MS + 100.0);
            world.pass();
        }
        assert_eq!(world.placed().len(), 3, "{exchange} {resident}");
        assert!(world.cancelled().is_empty());
    }
}

// the new stop filled or was cancelled before a refused cancel of the old one is sent again
#[test]
fn a_cancel_is_not_sent_again_once_the_new_stop_is_gone() {
    for (exchange, resident, mut world) in replacing_worlds() {
        let mut listing = listing_venue();
        world.venue = Box::new(move |action, orders| match action {
            Action::Cancel { .. } => fail("cancel refused"),
            other => listing(other, orders),
        });
        world.pass();
        assert_eq!(writes(&world), ["place", "cancel"], "{exchange} {resident}");
        world.clear();
        world.set_orders(vec![on(exchange, "old", 57_000.0)]);
        world.advance(WHOLE_PENDING_MS + 100.0);
        world.pass();
        assert!(
            !writes(&world).starts_with(&["cancel"]),
            "{exchange} {resident}: {:?}",
            writes(&world)
        );
    }
}

// a late replacement farther than both the old stop and the auto price never takes the old one's place
#[test]
fn a_farther_or_smaller_replacement_never_takes_the_old_stops_place() {
    for (exchange, resident, mut world) in replacing_worlds() {
        world.pass();
        world.clear();
        world.set_orders(vec![
            on(exchange, "old", 57_000.0),
            on(exchange, "stop", 56_000.0),
        ]);
        world.pass();
        assert!(
            !world.cancelled().contains(&"old".to_owned()),
            "{exchange} {resident}"
        );
    }
    let mut world = replacing("bitrue", resident());
    world.pass();
    world.set_orders(vec![
        sized("old", 1.0, 57_000.0),
        sized("stop", 0.4, 58_000.0),
    ]);
    world.pass();
    assert!(world.cancelled().is_empty());
}

fn cleared(world: &World) -> bool {
    let clears = |event: &Event| matches!(event, Event::ClearWarning { .. });
    world.events.iter().any(clears)
}

/// `old` at 57,000 beside its replacement `stop`, which showed late at 56,000, with the auto price back at `old`.
fn late_beside_old(exchange: &str, world: &mut World) {
    world.pricing.price.set(56_000.0);
    world.pass();
    world.advance(WHOLE_PENDING_MS + 100.0);
    world.pass();
    world.pricing.price.set(57_000.0);
    world.clear();
    world.set_orders(vec![
        on(exchange, "old", 57_000.0),
        on(exchange, "stop", 56_000.0),
    ]);
}

fn unneeded(price: f64) -> RuntimeMessage {
    let reason = Param::reason(Param::Text("cancel refused".into()));
    messages::auto_unneeded_stop(SYMBOL, PositionSide::Long, price, reason)
}

// it goes, never moved, on a current list and only while another covers the side
#[test]
fn a_late_farther_replacement_is_cancelled_on_a_current_list_only() {
    for (exchange, resident, mut world) in replacing_worlds() {
        late_beside_old(exchange, &mut world);
        world.orders_stale = true;
        for _ in 0..5 {
            world.pass();
            world.advance(WHOLE_PENDING_MS + 100.0);
        }
        assert!(world.sent.is_empty(), "{exchange} {resident}");
        world.orders_stale = false;
        world.pass();
        world.pass();
        assert_eq!(world.cancelled(), ["stop"], "{exchange} {resident}");
        assert!(world.placed().is_empty(), "{exchange} {resident}");
    }
}

#[test]
fn a_late_replacement_stays_and_moves_once_the_old_stop_is_gone() {
    for (exchange, resident, mut world) in replacing_worlds() {
        late_beside_old(exchange, &mut world);
        world.venue = Box::new(|action, orders| match action {
            Action::Cancel { .. } => fail("cancel refused"),
            other => ok_venue(other, orders),
        });
        world.pass();
        assert_eq!(world.cancelled(), ["stop"], "{exchange} {resident}");
        world.clear();
        world.set_orders(vec![on(exchange, "stop", 56_000.0)]);
        world.advance(WHOLE_PENDING_MS + 100.0);
        world.pass();
        world.pass();
        assert!(world.cancelled().is_empty(), "{exchange} {resident}");
        assert_eq!(world.placed().len(), 1, "{exchange} {resident}");
        assert_eq!(world.placed()[0].0, 57_000.0);
    }
}

#[test]
fn a_refused_cancel_of_a_late_replacement_backs_off_and_says_what_rests() {
    for (exchange, resident, mut world) in replacing_worlds() {
        late_beside_old(exchange, &mut world);
        world.venue = Box::new(|_, _| fail("cancel refused"));
        let mut sent_at = Vec::new();
        for _ in 0..190 {
            let before = world.sent.len();
            world.pass();
            if world.sent.len() > before {
                sent_at.push(world.now);
            }
            world.advance(1_000.0);
        }
        let gaps: Vec<f64> = sent_at.windows(2).map(|at| at[1] - at[0]).collect();
        let doubling = [2.0, 4.0, 8.0, 16.0, 32.0, 60.0, 60.0].map(|s| s * 1_000.0);
        assert_eq!(gaps, doubling, "{exchange} {resident}");
        assert_eq!(world.warnings(), [unneeded(56_000.0)]);
        world.clear();
        world.set_orders(vec![on(exchange, "old", 57_000.0)]);
        world.pass();
        assert!(cleared(&world), "{exchange} {resident}");
    }
}

/// Every replacement rests, and every cancel fails with `failure`.
fn uncancellable(world: &mut World, failure: fn() -> SendResult) {
    let mut listing = listing_venue();
    world.venue = Box::new(move |action, orders| match action {
        Action::Cancel { .. } => failure(),
        Action::ReadOrders { .. } => fail("no read"),
        other => listing(other, orders),
    });
}

fn unanswered() -> SendResult {
    SendResult::Failed {
        message: "timed out".into(),
        may_have_taken_effect: true,
        fields: Default::default(),
    }
}

// TS: "is asked again after 2 s, doubling to a minute …" and "… at once when the position or its stops change"
#[test]
fn a_refused_cancel_of_the_old_stop_backs_off_and_ends_its_wait_on_a_change() {
    for (exchange, resident, mut world) in replacing_worlds() {
        uncancellable(&mut world, || fail("cancel refused"));
        let mut sent_at = Vec::new();
        for _ in 0..190 {
            let before = world.cancelled().len();
            world.pass();
            if world.cancelled().len() > before {
                sent_at.push(world.now);
            }
            world.advance(1_000.0);
        }
        let gaps: Vec<f64> = sent_at.windows(2).map(|at| at[1] - at[0]).collect();
        let doubling = [2.0, 4.0, 8.0, 16.0, 32.0, 60.0, 60.0].map(|s| s * 1_000.0);
        assert_eq!(gaps, doubling, "{exchange} {resident}");
        assert_eq!(world.placed().len(), 1, "{exchange} {resident}");
        assert_eq!(world.warnings().len(), 1, "{exchange} {resident}");
        assert!(world.warnings()[0].text.contains("Both stops rest"));
        world.clear();
        world.positions = vec![long(0.5)];
        world.pass();
        let again = world.cancelled().iter().filter(|id| *id == "old").count();
        assert_eq!(again, 1, "{exchange} {resident}");
    }
}

// the target can move while the cancel is out: the notice names where the new stop was placed
#[test]
fn the_notice_of_a_refused_cancel_names_the_price_the_new_stop_was_placed_at() {
    for (exchange, resident, mut world) in replacing_worlds() {
        let (mut listing, target) = (listing_venue(), Rc::clone(&world.pricing.price));
        world.venue = Box::new(move |action, orders| match action {
            Action::Cancel { .. } => {
                target.set(55_000.0);
                fail("cancel refused")
            }
            other => listing(other, orders),
        });
        world.pass();
        let said = &world.warnings()[0];
        assert_eq!(
            said.params["price"],
            Param::Number(58_000.0),
            "{exchange} {resident}"
        );
    }
}

// TS: "is sent no second cancel … before a list asked for later shows it", open and flat
#[test]
fn a_cancel_that_may_have_landed_waits_for_a_later_order_list() {
    for failure in [unanswered, || {
        fail("Order was never placed, already canceled, or filled.")
    }] {
        for closed in [false, true] {
            for (exchange, resident, mut world) in replacing_worlds() {
                let case = format!("{exchange} {resident} {closed}");
                uncancellable(&mut world, failure);
                world.pass();
                let sent_at = world.now;
                world.orders_read_at = Some(sent_at);
                if closed {
                    world.positions.clear();
                    world.set_orders(vec![on(exchange, "old", 57_000.0)]);
                }
                settle_for(&mut world, 40);
                assert_eq!(world.cancelled(), ["old"], "{case}");
                let refused = matches!(failure(), SendResult::Failed { may_have_taken_effect, .. } if may_have_taken_effect);
                assert_eq!(world.warnings().is_empty(), !refused, "{case}");
                world.orders_read_at = Some(world.now);
                world.advance(MOVE_RETRY_MAX_MS);
                world.pass();
                world.pass();
                assert_eq!(world.cancelled(), ["old", "old"], "{case}");
            }
        }
    }
}

// the new stop fired and closed the trade: only the old one's cancel goes again, once the side has looked flat a while
#[test]
fn a_closed_trades_replaced_stop_is_cancelled_with_the_leftovers_guards() {
    for (exchange, resident, mut world) in replacing_worlds() {
        let mut listing = listing_venue();
        world.venue = Box::new(move |action, orders| match action {
            Action::Cancel { .. } => fail("cancel refused"),
            other => listing(other, orders),
        });
        world.pass();
        assert_eq!(writes(&world), ["place", "cancel"], "{exchange} {resident}");
        world.clear();
        world.positions.clear();
        world.set_orders(vec![on(exchange, "old", 57_000.0)]);
        world.orders_stale = true;
        world.pass();
        world.advance(CONSOLIDATE_SETTLE_MS + 1.0);
        world.pass();
        assert!(world.sent.is_empty(), "an out-of-date list");
        world.orders_stale = false;
        world.pass();
        assert!(world.sent.is_empty(), "not flat for long enough");
        world.advance(CONSOLIDATE_SETTLE_MS + 1.0);
        world.pass();
        assert_eq!(writes(&world), ["cancel"], "{exchange} {resident}");
        assert_eq!(world.cancelled(), ["old"]);
        assert_eq!(world.warnings(), [unneeded(57_000.0)]);
        // an incomplete list proves nothing
        world.clear();
        world.positions_complete = false;
        world.advance(WHOLE_PENDING_MS);
        world.pass();
        assert!(world.sent.is_empty(), "{exchange} {resident}");
    }
}

/// Bitrue with a max lot of 5, whose engine lists `10` as two rows of 5, untagged, answering their ids or none.
fn split_world(maintainer: MaintainerState, stops: &[(&str, f64, f64)], held: f64) -> World {
    let mut world = replacing("bitrue", maintainer);
    world.amount_limits = AmountLimits {
        min: 0.001,
        max: 5.0,
    };
    world.positions = vec![long(held)];
    world.set_orders(
        stops
            .iter()
            .map(|(id, size, at)| sized(id, *size, *at))
            .collect(),
    );
    world
}

fn splitting_venue(named: bool) -> VenueAnswer {
    let mut sent = 0;
    Box::new(move |action, orders| match action {
        Action::PlaceStop { price, amount, .. } => {
            sent += 1;
            assert!(sent < 40, "it sends without end");
            let lots = (amount / 5.0).ceil() as usize;
            let ids: Vec<String> = (0..lots).map(|part| format!("p{sent}-{part}")).collect();
            for id in &ids {
                let row = sized(id, amount / lots as f64, *price);
                orders.push(Rc::new(untagged(row)));
            }
            SendResult::Done {
                ids: if named { ids } else { Vec::new() },
            }
        }
        Action::Cancel { orders: gone } => {
            orders.retain(|o| !gone.iter().any(|gone| gone.id == o.id));
            ok_venue(action, orders)
        }
        _ => ok_venue(action, orders),
    })
}

fn settle_for(world: &mut World, passes: usize) {
    for _ in 0..passes {
        world.pass();
        world.advance(3_100.0);
    }
}

// one row of a split stop is not the replacement: judged alone, the next pass placed a second full set
#[test]
fn every_part_of_a_split_replacement_counts_as_it() {
    for (resident, named) in [(false, true), (false, false), (true, true)] {
        let maintainer = if resident {
            self::resident()
        } else {
            MaintainerState::default()
        };
        let mut world = split_world(maintainer, &[("old", 10.0, 57_000.0)], 10.0);
        world.venue = splitting_venue(named);
        settle_for(&mut world, 20);
        assert_eq!(world.placed(), [(58_000.0, 10.0)], "{resident} {named}");
        assert_eq!(world.cancelled(), ["old"], "{resident} {named}");
        let rests: Vec<f64> = world.orders.iter().map(|o| o.remaining).collect();
        assert_eq!(rests, [5.0, 5.0]);
        assert!(world.warnings().is_empty());
    }
}

// a replacement that rests too small would again: the old stop stays, whichever way it was moving
#[test]
fn a_replacement_that_rests_too_small_is_not_sent_again() {
    for target in [58_000.0, 56_000.0] {
        for resident in [false, true] {
            let maintainer = if resident {
                self::resident()
            } else {
                MaintainerState::default()
            };
            let mut world = split_world(maintainer, &[("old", 4.0, 57_000.0)], 4.0);
            world.pricing.price.set(target);
            world.venue = Box::new(|action, orders| match action {
                Action::PlaceStop { price, .. } => {
                    assert!(orders.len() < 40, "it sends without end");
                    let id = format!("small-{}", orders.len());
                    orders.push(Rc::new(sized(&id, 3.0, *price)));
                    SendResult::Done { ids: vec![id] }
                }
                Action::Cancel { orders: gone } => {
                    orders.retain(|o| !gone.iter().any(|gone| gone.id == o.id));
                    ok_venue(action, orders)
                }
                _ => ok_venue(action, orders),
            });
            settle_for(&mut world, 60);
            assert_eq!(world.placed().len(), 1, "{target} {resident}");
            assert!(!world.cancelled().contains(&"old".to_owned()));
            assert_eq!(world.warnings().len(), 1, "{target} {resident}");
        }
    }
}

// another part covers its own size, not this one's: `a` went with half the side left uncovered
#[test]
fn a_part_never_stands_in_for_another() {
    for resident in [false, true] {
        let maintainer = if resident {
            self::resident()
        } else {
            MaintainerState::default()
        };
        let stops = [("a", 5.0, 57_000.0), ("b", 5.0, 57_000.0)];
        let mut world = split_world(maintainer, &stops, 10.0);
        let mut listing = splitting_venue(true);
        world.venue = Box::new(move |action, orders| match action {
            Action::Cancel { .. } => fail("cancel refused"),
            other => listing(other, orders),
        });
        world.pass();
        assert!(world.cancelled().contains(&"a".to_owned()), "{resident}");
        world.clear();
        world.set_orders(vec![sized("a", 5.0, 57_000.0), sized("b", 5.0, 57_000.0)]);
        world.venue = Box::new(ok_venue);
        world.advance(WHOLE_PENDING_MS + 100.0);
        settle_for(&mut world, 6);
        assert!(world.cancelled().is_empty(), "{resident}");
    }
}

// the refused cancel of a stop the side does not need holds up no sizing
#[test]
fn the_stop_grows_while_a_late_replacement_will_not_go() {
    for resident in [false, true] {
        let maintainer = if resident {
            self::resident()
        } else {
            MaintainerState::default()
        };
        let mut world = replacing("bitrue", maintainer);
        late_beside_old("bitrue", &mut world);
        world.venue = Box::new(|action, _| match action {
            Action::Cancel { .. } => fail("cancel refused"),
            _ => SendResult::Done {
                ids: vec!["grown".into()],
            },
        });
        world.pass();
        assert_eq!(writes(&world), ["cancel"], "{resident}");
        world.positions = vec![long(3.0)];
        world.pass();
        assert_eq!(world.placed(), [(57_000.0, 3.0)], "{resident}");
    }
}

// a trader's own stop at the sent price is never taken for the resident's
#[test]
fn a_resident_never_takes_a_traders_stop_for_its_replacement() {
    for exchange in ["hyperliquid", "bitrue"] {
        let mut world = replacing(exchange, resident());
        world.pass();
        let theirs = untagged(on(exchange, "theirs", 58_000.0));
        world.set_orders(vec![on(exchange, "old", 57_000.0), theirs]);
        for _ in 0..3 {
            world.pass();
            world.advance(WHOLE_PENDING_MS + 100.0);
        }
        assert_eq!(writes(&world), ["place"], "{exchange}");
    }
}

// an entry's attached stop resting at the sent price and size is that entry's, never the replacement
#[test]
fn an_entrys_attached_stop_is_never_taken_for_the_replacement() {
    for attached in [true, false] {
        let mut world = replacing("bitrue", MaintainerState::default());
        // taken with no id, so its row is known by price and size alone
        world.venue = Box::new(|_, _| SendResult::Done { ids: Vec::new() });
        world.pass();
        let row = Order {
            parent_id: attached.then(|| "entry".into()),
            ..untagged(on("bitrue", "leg", 58_000.0))
        };
        world.set_orders(vec![on("bitrue", "old", 57_000.0), row]);
        world.pass();
        let cancelled = if attached { vec![] } else { vec!["old"] };
        assert_eq!(world.cancelled(), cancelled, "attached: {attached}");
    }
}

// TEAL-1080: the venue took the move and the stop never moved
#[test]
fn an_accepted_move_that_never_shows_is_warned_about_and_retried() {
    let mut world = World::new();
    world.set_orders(vec![stop("a", 57_000.0)]);
    world.pass();
    assert_eq!(world.amends().len(), 1);
    let check = |e: &Event| matches!(e, Event::CheckPastLossAfter { delay_ms, .. } if *delay_ms == MOVE_DEADLINE_MS);
    assert!(world.events.iter().any(check));
    world.advance(MOVE_DEADLINE_MS - 1.0);
    world.pass();
    assert!(world.warnings().is_empty(), "a list may lag the answer");
    world.advance(1.0);
    world.pass();
    let said = messages::auto_stop_past(SYMBOL, PositionSide::Long, 58_000.0);
    assert_eq!(world.warnings(), [said]);
    let retry = |e: &Event| matches!(e, Event::RetryAfter { .. });
    assert!(world.events.iter().any(retry));

    world.clear();
    world.set_orders(vec![stop("a", 58_000.0)]);
    world.pass();
    let cleared = |e: &Event| matches!(e, Event::ClearWarning { .. });
    assert!(world.events.iter().any(cleared));
}

// TS: "protects the side by itself when none comes" (TEAL-939): only its take profit was cancelled,
// so Bitunix may place the trader's stop again; nothing of ours goes into that gap for 5 s
#[test]
fn bitunix_waits_for_the_traders_stop_to_be_put_back() {
    let mut world = World::new();
    world.exchange = "bitunix".into();
    world.set_orders(vec![untagged(stop("77__9__sl", 55_000.0))]);
    world.pass();
    assert!(world.placed().is_empty());
    world.set_orders(Vec::new());
    world.pass();
    assert!(world.placed().is_empty());
    assert_eq!(world.recheck(), Some(PUT_BACK_MS));
    world.advance(4_500.0);
    world.pass();
    assert!(world.placed().is_empty());
    world.advance(1_000.0);
    world.pass();
    assert_eq!(world.placed(), vec![(58_000.0, 0.0)]);
}

// TEAL-1099: a side missing from an out-of-date positions list keeps its wait for the stop's return
#[test]
fn an_out_of_date_positions_list_never_ends_the_wait_for_a_put_back() {
    for (stale, placed) in [(true, 0), (false, 1)] {
        let mut world = World::new();
        world.exchange = "bitunix".into();
        world.set_orders(vec![untagged(stop("77__9__sl", 55_000.0))]);
        world.pass();
        world.set_orders(Vec::new());
        world.positions_stale = stale;
        let position = std::mem::take(&mut world.positions);
        world.pass();
        world.positions = position;
        world.clear();
        world.pass();
        assert_eq!(world.placed().len(), placed, "stale: {stale}");
    }
}

// TS: "counts from when the old stop is gone, and waits 20 seconds at most" (TEAL-939)
#[test]
fn bitunix_counts_the_put_back_from_the_old_stop_gone_and_waits_20_s_at_most() {
    let shared = untagged(stop("77__9__sl", 55_000.0));
    let leaving = Order {
        status: OrderStatus::Canceling,
        ..shared.clone()
    };
    let mut world = World::new();
    world.exchange = "bitunix".into();
    world.set_orders(vec![shared.clone()]);
    world.pass();
    world.set_orders(vec![leaving.clone()]);
    world.pass();
    world.advance(8_000.0);
    world.set_orders(Vec::new());
    world.pass();
    world.advance(4_500.0);
    world.pass();
    assert!(world.placed().is_empty());
    world.advance(1_000.0);
    world.pass();
    assert_eq!(world.placed().len(), 1);

    // still shown as being cancelled: the wait ends 20 s after it started leaving
    let mut world = World::new();
    world.exchange = "bitunix".into();
    world.set_orders(vec![shared]);
    world.pass();
    world.set_orders(vec![leaving]);
    world.pass();
    world.advance(19_500.0);
    world.pass();
    assert!(world.placed().is_empty());
    world.advance(1_000.0);
    world.pass();
    assert_eq!(world.placed().len(), 1);
}

/// An Orderly positional stop as the venue lists it: untagged, under its pair's group id.
fn orderly_slot_stop(id: &str, group: &str, price: f64) -> Order {
    Order {
        parent_id: Some(group.into()),
        extra: Some(OrderExtra {
            stop_scope: Some(crate::types::OrderStopScope::Standalone),
            conditional_order_price: None,
            filled_in_placement_units: None,
        }),
        ..untagged(stop(id, price))
    }
}

/// Auto SL places its whole stop on Orderly and sees it rest under group `g1`.
fn orderly_with_own_stop() -> World {
    orderly_with_own_stop_in(state())
}

fn orderly_with_own_stop_in(state: AutoStopState) -> World {
    let mut world = World::new();
    world.state = state;
    world.exchange = "woofi".into();
    world.state.mark_auto_stop_ownership_fresh();
    world.set_orders(Vec::new());
    world.pass();
    assert_eq!(world.placed(), vec![(58_000.0, 0.0)]);
    world.set_orders(vec![orderly_slot_stop("stop", "g1", 58_000.0)]);
    world.advance(1_000.0);
    world.pass();
    world.sent.clear();
    world
}

// TEAL-956 hold: the trader replacing or cancelling a take profit makes Orderly rebuild the pair,
// so Auto SL's stop returns under a new id. Its trigger, recorded per symbol and side, keeps it own.
#[test]
fn orderly_keeps_its_stop_rebuilt_under_a_new_id_at_its_price() {
    let mut world = orderly_with_own_stop();
    let rebuilt = orderly_slot_stop("rebuilt", "g2", 58_000.0);
    world.set_orders(vec![rebuilt.clone()]);
    world.advance(1_000.0);
    world.pass();
    assert!(world.sent.is_empty(), "no second stop: {:?}", world.sent);
    assert!(
        world
            .state
            .owns_auto_stop(&rebuilt, &world.orders, ACCOUNT, world.now)
    );

    // and it keeps moving it: a tighter auto price amends the rebuilt stop
    world.pricing.price.set(58_500.0);
    world.advance(1_000.0);
    world.pass();
    assert_eq!(
        world.amends(),
        vec![("rebuilt".into(), Some(58_500.0), None)]
    );
}

// The control: a stop the rebuild left at another price, or on the other side, is the trader's.
#[test]
fn orderly_takes_no_rebuilt_stop_at_another_price_or_side() {
    let mut world = orderly_with_own_stop();
    let elsewhere = orderly_slot_stop("theirs", "g2", 57_500.0);
    world.set_orders(vec![elsewhere.clone()]);
    world.advance(1_000.0);
    world.pass();
    assert!(
        !world
            .state
            .owns_auto_stop(&elsewhere, &world.orders, ACCOUNT, world.now)
    );
    assert!(world.amends().is_empty() && world.placed().is_empty());

    let short_side = Order {
        side: OrderSide::Buy,
        ..orderly_slot_stop("short", "g3", 58_000.0)
    };
    assert!(!world.state.owns_auto_stop(
        &short_side,
        &[Rc::new(short_side.clone())],
        ACCOUNT,
        world.now
    ));
}

// TEAL-871 keeps the resident from adopting a stop by price alone. No take profit changed here, so this
// is not Orderly's own rebuild, which the resident follows only then (TEAL-1005): the stop is the
// trader's, and the resident neither places a second one nor moves it.
#[test]
fn orderly_resident_stands_aside_on_its_rebuilt_stop() {
    let mut world = orderly_with_own_stop_in(state().resident());
    let rebuilt = orderly_slot_stop("rebuilt", "g2", 58_000.0);
    world.set_orders(vec![rebuilt.clone()]);
    world.pricing.price.set(58_500.0);
    world.advance(31_000.0);
    world.pass();
    assert!(
        world.sent.is_empty(),
        "the resident stands aside: {:?}",
        world.sent
    );
    assert!(
        !world
            .state
            .owns_auto_stop(&rebuilt, &world.orders, ACCOUNT, world.now)
    );
}

/// The numbers of the orders reads a world's passes asked for.
fn reads(world: &World) -> Vec<u64> {
    world
        .events
        .iter()
        .filter_map(|event| match event {
            Event::ReadOrders { read, .. } => Some(*read),
            _ => None,
        })
        .collect()
}

fn unproven(world: &World) -> usize {
    world
        .events
        .iter()
        .filter(|event| matches!(event, Event::FirstStopUnproven { .. }))
        .count()
}

fn reading_world() -> World {
    let mut world = World::new();
    world.maintainer = MaintainerState::default().reading_before_first_stop();
    world.set_orders(Vec::new());
    world
}

fn covering(read: u64) -> Box<dyn Fn(u64) -> OrdersRead> {
    Box::new(move |asked| {
        if asked == read {
            OrdersRead::Covers
        } else {
            OrdersRead::Pending
        }
    })
}

/// Looks at the side as its own rechecks do, until it writes: how long that took.
fn wait_for_the_stop(world: &mut World, step_ms: f64) -> f64 {
    let from = world.now;
    for _ in 0..100 {
        world.pass();
        if !writes(world).is_empty() {
            return world.now - from;
        }
        world.advance(step_ms);
    }
    panic!("no stop after {} ms", world.now - from);
}

// TEAL-1002, NX #11900: a first stop waits for a read asked for once the side was empty. The
// control places on its first pass.
#[test]
fn reading_before_first_stop_places_once_its_read_covers() {
    let mut control = World::new();
    control.set_orders(Vec::new());
    control.pass();
    assert_eq!(writes(&control), ["place"]);
    assert!(reads(&control).is_empty());

    let mut world = reading_world();
    world.pass();
    world.advance(FIRST_STOP_LOOK_MS + 100.0);
    world.pass();
    assert!(writes(&world).is_empty());
    assert_eq!(world.recheck(), Some(FIRST_STOP_LOOK_MS));
    world.orders_read = covering(reads(&world)[0]);
    world.pass();
    assert_eq!(writes(&world), ["place"]);
    assert_eq!(unproven(&world), 0);
}

// TEAL-1006: no side waits for a read without end. A read that never covers costs 3 s and two asks
// under one token; one the host can never prove costs nothing.
#[test]
fn a_first_stop_is_placed_when_no_read_ever_covers_it() {
    let mut world = reading_world();
    let waited = wait_for_the_stop(&mut world, FIRST_STOP_LOOK_MS + 100.0);
    assert!(
        (FIRST_STOP_READ_WAIT_MS..FIRST_STOP_READ_WAIT_MS + 700.0).contains(&waited),
        "{waited}"
    );
    assert_eq!(reads(&world), [1, 1], "asked again under one token");
    assert_eq!(unproven(&world), 1);

    let mut world = reading_world();
    world.orders_read = Box::new(|_| OrdersRead::Unprovable);
    assert_eq!(wait_for_the_stop(&mut world, 1.0), 0.0);
    assert!(reads(&world).is_empty());
    assert_eq!(unproven(&world), 1);
}

// Passes too far apart to watch the side, or a clock set back, cannot stretch the wait: the first
// break reads again and the second places.
#[test]
fn breaks_in_the_watch_cannot_hold_a_first_stop_for_good() {
    let mut slow = reading_world();
    assert_eq!(wait_for_the_stop(&mut slow, 60_000.0), 120_000.0);
    assert_eq!(reads(&slow), [1, 2]);

    let mut set_back = reading_world();
    set_back.pass();
    set_back.advance(-3_600_000.0);
    let waited = wait_for_the_stop(&mut set_back, FIRST_STOP_LOOK_MS + 100.0);
    assert!(waited < FIRST_STOP_READ_WAIT_MS + 700.0, "{waited}");
}

// Every wait before the gate still comes first: a refused first stop backs off, then its next one
// reads again rather than reusing the spent bound.
#[test]
fn a_refused_unproven_stop_still_waits_out_its_backoff() {
    let mut world = reading_world();
    world.venue = Box::new(|_, _| fail("refused"));
    wait_for_the_stop(&mut world, FIRST_STOP_LOOK_MS + 100.0);
    world.advance(WHOLE_PENDING_MS - 1.0);
    world.pass();
    assert_eq!(writes(&world), ["place"], "backing off");
    world.advance(2.0);
    world.pass();
    assert_eq!(writes(&world), ["place"], "reads first");
    for _ in 0..6 {
        world.advance(FIRST_STOP_LOOK_MS + 100.0);
        world.pass();
    }
    assert_eq!(writes(&world), ["place", "place"]);
}

// A read asked for before the side was unwatched, before it last had a stop, or before another
// writer acted proves nothing: a stop may have been placed since that the store has not shown.
#[test]
fn a_first_stop_read_speaks_only_for_one_watched_emptiness() {
    type Between = fn(&mut World);
    let cases: [(&str, Between); 4] = [
        ("a break in the watch", |world| {
            world.advance(FIRST_STOP_GAP_MS + 1.0);
        }),
        ("a stop on the side", |world| {
            world.set_orders(vec![stop("a", 58_000.0)]);
            world.pass();
            world.set_orders(Vec::new());
        }),
        ("the side flat", |world| {
            world.positions = Vec::new();
            world.pass();
            world.positions = vec![long(1.0)];
        }),
        ("another writer", |world| {
            world.maintainer.forget_orders_reads();
        }),
    ];
    for (case, between) in cases {
        let mut world = reading_world();
        world.pass();
        assert_eq!(reads(&world), [1], "{case}");
        between(&mut world);
        world.orders_read = covering(1);
        world.pass();
        assert!(writes(&world).is_empty(), "{case}");
        assert_eq!(reads(&world), [1, 2], "{case}: asks a read of its own");
        world.orders_read = covering(2);
        world.pass();
        assert_eq!(writes(&world), ["place"], "{case}");
    }
}

// TEAL-631 telemetry, as the TS maintainer test "records the rejected first stop with its venue
// code and the window from start through overdue to stopLive" runs it

fn of_type<'a>(records: &'a [Value], kind: &str) -> Vec<&'a Value> {
    records.iter().filter(|r| r["type"] == kind).collect()
}

fn refused_by_venue(action: &Action, _: &mut Vec<Rc<Order>>) -> SendResult {
    match action {
        Action::PlaceStop { .. } => SendResult::Failed {
            message: "TriggerPrice too far from mark price".into(),
            may_have_taken_effect: false,
            fields: FailureFields {
                outcome: Some("rejected".into()),
                kind: Some("rejected".into()),
                code: None,
                venue_code: Some("110092".into()),
                ..FailureFields::default()
            },
        },
        _ => SendResult::Done { ids: Vec::new() },
    }
}

#[test]
fn records_a_refused_first_stop_and_its_window_through_overdue_to_stop_live() {
    let mut world = World::new();
    world.state.mark_auto_stop_ownership_fresh();
    world.set_orders(Vec::new());
    world.venue = Box::new(refused_by_venue);
    world.pass();
    let records = world.records();
    let decision = &of_type(&records, "decision")[0];
    assert_eq!(decision["account"], "main");
    assert_eq!(decision["exchange"], "bybit");
    assert_eq!(decision["side"], "long");
    assert_eq!(decision["decision"]["result"], "price");
    assert_eq!(decision["decision"]["price"], 58_000.0);
    assert_eq!(decision["decision"]["via"], "maxLoss");
    assert_eq!(decision["decision"]["positionSize"], 1.0);
    assert_eq!(decision["decision"]["entryPrice"], 60_000.0);
    assert_eq!(decision["decision"]["stops"], 0);
    let writes = of_type(&records, "write");
    let phases: Vec<_> = writes
        .iter()
        .map(|w| w["phase"].as_str().unwrap())
        .collect();
    assert_eq!(phases, ["sent", "rejected", "retryScheduled"]);
    assert_eq!(writes[0]["action"], "place");
    assert_eq!(writes[0]["price"], 58_000.0);
    assert_eq!(writes[1]["error"]["venueCode"], "110092");
    assert_eq!(
        writes[1]["error"]["message"],
        "TriggerPrice too far from mark price"
    );
    assert_eq!(writes[2]["retryInMs"], WHOLE_PENDING_MS);
    assert_eq!(writes[2]["error"]["venueCode"], "110092");
    let windows = of_type(&records, "unprotected");
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0]["phase"], "start");
    assert_eq!(windows[0]["reason"], "placementRejected");
    assert_eq!(windows[0]["decision"]["result"], "price");
    let warnings: Vec<_> = of_type(&records, "lifecycle")
        .into_iter()
        .filter(|r| r["event"] == "warning")
        .collect();
    assert_eq!(warnings.len(), 1, "{records:#?}");

    // one overdue per episode, however often the host's timer fires
    assert_eq!(
        world.maintainer.next_unprotected_overdue(),
        Some(T0 + UNPROTECTED_REPORT_AFTER_MS)
    );
    world.clear();
    world.advance(UNPROTECTED_REPORT_AFTER_MS);
    for _ in 0..5 {
        world.maintainer.check_unprotected(world.now);
        world.events.extend(world.maintainer.take_events());
    }
    let records = world.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["phase"], "overdue");
    assert_eq!(records[0]["durationMs"], UNPROTECTED_REPORT_AFTER_MS);
    assert_eq!(records[0]["lastError"]["venueCode"], "110092");
    assert_eq!(world.maintainer.next_unprotected_overdue(), None);

    // the venue takes the retry; the window stays open until the stop shows
    world.clear();
    world.venue = Box::new(ok_venue);
    world.pass();
    let records = world.records();
    let phases: Vec<_> = of_type(&records, "write")
        .iter()
        .map(|w| w["phase"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(phases, ["sent", "acked"]);
    assert_eq!(of_type(&records, "write")[1]["orderIds"], json!(["stop"]));
    assert!(of_type(&records, "unprotected").is_empty());
    world.clear();
    world.set_orders(vec![stop("stop", 58_000.0)]);
    world.advance(1_000.0);
    world.pass();
    let records = world.records();
    let windows = of_type(&records, "unprotected");
    assert_eq!(windows.len(), 1, "{records:#?}");
    assert_eq!(windows[0]["phase"], "end");
    assert_eq!(windows[0]["endReason"], "stopLive");
    assert_eq!(
        windows[0]["durationMs"],
        UNPROTECTED_REPORT_AFTER_MS + 1_000.0
    );
    // its own placement is never a stop taken over
    assert!(of_type(&records, "lifecycle").is_empty(), "{records:#?}");
}

#[test]
fn records_each_acked_move_as_a_tighten_and_one_decision_per_change() {
    let mut world = World::new();
    world.pass();
    world.pass();
    let records = world.records();
    assert_eq!(of_type(&records, "decision").len(), 1);
    let writes = of_type(&records, "write");
    assert_eq!(writes[0]["action"], "amend");
    assert_eq!(writes[0]["orderId"], "a");
    assert_eq!(writes[1]["phase"], "acked");
    let moves: Vec<_> = of_type(&records, "lifecycle")
        .into_iter()
        .filter(|r| r["event"] == "tightened")
        .collect();
    assert_eq!(moves[0]["orderId"], "a");
    assert_eq!(moves[0]["from"], 57_000.0);
    assert_eq!(moves[0]["to"], 58_000.0);
    // the side has stops throughout: no window opens
    assert!(of_type(&records, "unprotected").is_empty());
}

#[test]
fn a_side_seen_flat_ends_its_window() {
    let mut world = World::new();
    world.state.mark_auto_stop_ownership_fresh();
    world.set_orders(Vec::new());
    world.venue = Box::new(refused_by_venue);
    world.pass();
    world.clear();
    world.positions = Vec::new();
    world.advance(4_000.0);
    world.pass();
    let records = world.records();
    let windows = of_type(&records, "unprotected");
    assert_eq!(windows.len(), 1, "{records:#?}");
    assert_eq!(windows[0]["endReason"], "flat");
    assert_eq!(windows[0]["durationMs"], 4_000.0);
}

/// The tighten of the side's stops that goes before an opening order, on `world` as it is.
fn tighten_before_an_entry(world: &mut World) -> SidePass {
    let legs = vec![Leg {
        price: 60_000.0,
        native_size: 0.001,
        market_filled: true,
        trigger: None,
    }];
    let plan = {
        let book = book(&world.orders, MaxLoss::Amount { value: 100.0 });
        let remaining_native = |_: &Order| None;
        let view = StoreView {
            exchange_name: &world.exchange,
            orders: &world.orders,
            positions: &world.positions,
            positions_loaded: true,
            balance_loaded: true,
            positions_cover: &|_| true,
            positions_requested_at: None,
            positions_undated: 0,
            private_live: true,
            orders_loaded: true,
            orders_list_read: true,
            orders_stale: false,
            positions_stale: false,
            account_orders_read_at: None,
            orders_read: &|_| OrdersRead::Pending,
            market: Some(&world.market),
            amount_limits: AmountLimits::default(),
            live_book: Some(&book),
            remaining_native: &remaining_native,
            count_may_be_low: false,
            price_is_old: false,
        };
        plan_side(
            &world.pricing,
            &mut world.state,
            ACCOUNT,
            &view,
            SYMBOL,
            PositionSide::Long,
            Some(&legs),
            T0,
        )
        .unwrap()
    };
    let mut pass = SidePass::tighten(ACCOUNT, SYMBOL, PositionSide::Long, K, M, plan, legs);
    let mut step = world.step(|pass, ctx| pass.next(ctx), &mut pass);
    while let PassStep::Send(action) = step {
        let result = (world.venue)(&action, &mut world.orders);
        world.sent.push(action);
        step = world.step(|pass, ctx| pass.resolve(ctx, result.clone()), &mut pass);
    }
    pass
}

// the opening goes on: the exchange took the move, though its row still reads updating
#[test]
fn a_pre_entry_tighten_ends_with_its_accepted_move() {
    let mut world = World::new();
    world.exchange = "okx".into();
    world.set_orders(vec![stop("loose", 57_000.0)]);
    world.venue = Box::new(|action, orders| {
        if let (Action::Amend { .. }, Some(row)) = (action, orders.first_mut()) {
            Rc::make_mut(row).status = OrderStatus::Updating;
        }
        ok_venue(action, orders)
    });
    let pass = tighten_before_an_entry(&mut world);
    assert_eq!(pass.tighten_result(), Some(&TightenResult::Done));
    assert!(world.placed().is_empty(), "{:?}", world.sent);
}

#[test]
fn a_failed_pre_entry_tighten_records_the_gate_refusal_behind_it() {
    let mut world = World::new();
    world.exchange = "bitrue".into();
    world.set_orders(vec![stop("loose", 57_000.0)]);
    world.venue = Box::new(refused_by_venue);
    let pass = tighten_before_an_entry(&mut world);
    assert!(matches!(
        pass.tighten_result(),
        Some(TightenResult::Failed(_))
    ));
    let records = world.records();
    let writes = of_type(&records, "write");
    assert_eq!(writes[0]["action"], "replace");
    assert_eq!(writes[0]["orderId"], "loose");
    let refusals = of_type(&records, "gateRefusal");
    assert_eq!(refusals.len(), 1, "{records:#?}");
    assert!(
        refusals[0]["message"]
            .as_str()
            .unwrap()
            .contains("TriggerPrice too far from mark price")
    );
    assert_eq!(refusals[0]["decision"]["candidate"], true);
    assert_eq!(refusals[0]["lastError"]["venueCode"], "110092");
}

#[test]
fn a_replacement_at_the_stops_own_trigger_is_recorded_as_a_resize() {
    let mut world = World::new();
    world.exchange = "bitrue".into();
    world.set_orders(vec![sized("own", 0.5, 58_000.0)]);
    world.pass();
    let records = world.records();
    let writes = of_type(&records, "write");
    assert_eq!(writes[0]["action"], "replace", "{records:#?}");
    assert_eq!(writes[0]["size"], 1.0);
    let moves: Vec<_> = of_type(&records, "lifecycle")
        .into_iter()
        .filter(|r| r["event"] != "warning")
        .collect();
    assert_eq!(moves.len(), 1, "{records:#?}");
    assert_eq!(moves[0]["event"], "resized");
    assert_eq!(moves[0]["orderId"], "own");
}

#[test]
fn a_symbol_left_with_nothing_ends_its_window_and_is_forgotten() {
    let mut world = World::new();
    world.state.mark_auto_stop_ownership_fresh();
    world.set_orders(Vec::new());
    world.venue = Box::new(refused_by_venue);
    world.pass();
    world.clear();
    // an incomplete list proves nothing, nor does an out-of-date one (TEAL-1099): the window stays open
    let round = |world: &mut World, cover: &dyn Fn(&str) -> bool, stale: bool| {
        world.maintainer.begin_account_round(
            &mut world.state,
            ACCOUNT,
            "bybit",
            &[],
            &[],
            true,
            cover,
            true,
            false,
            stale,
            &|_, _| false,
            world.now + 1_000.0,
        );
        world.events.extend(world.maintainer.take_events());
    };
    assert!(!world.maintainer.sides_seen_open.is_empty());
    for (complete, stale) in [(false, false), (true, true)] {
        round(&mut world, &|_| complete, stale);
        assert!(world.records().is_empty(), "{complete} {stale}");
        assert!(!world.maintainer.sides_seen_open.is_empty());
    }
    // nor does one that covers every market but this one (TEAL-1258); one that covers this one ends it
    round(&mut world, &|symbol| symbol != SYMBOL, false);
    assert!(world.records().is_empty() && !world.maintainer.sides_seen_open.is_empty());
    round(&mut world, &|symbol| symbol == SYMBOL, false);
    assert!(world.maintainer.sides_seen_open.is_empty());
    let records = world.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["endReason"], "flat");
    // the side's memory went with it: its next trade records its decision afresh
    world.clear();
    world.positions = vec![long(1.0)];
    world.venue = Box::new(ok_venue);
    world.advance(60_000.0);
    world.pass();
    assert_eq!(of_type(&world.records(), "decision").len(), 1);
}

/// TS `slotStop(venue, id, price)` on WOO, BloFin and OKX: a whole stop listed at size 0, unmarked.
fn slot_stop(id: &str, price: f64) -> Order {
    untagged(stop(id, price))
}

fn whole_take_profit() -> Order {
    Order {
        order_type: OrderType::TakeProfit,
        ..slot_stop("tp", 65_000.0)
    }
}

fn world_on(venue: &str, contracts: f64, orders: Vec<Order>) -> World {
    let mut world = World::new();
    world.exchange = venue.into();
    world.state.mark_auto_stop_ownership_fresh();
    world.positions = vec![long(contracts)];
    world.set_orders(orders);
    world
}

/// WOO at a max lot of 0.002, its whole slot held by the trader's take profit.
fn woo_parts(contracts: f64, parts: &[(&str, f64)]) -> World {
    let own = parts.iter().map(|(id, size)| sized(id, *size, 58_000.0));
    let orders = std::iter::once(whole_take_profit()).chain(own).collect();
    let mut world = world_on("woo", contracts, orders);
    world.amount_limits = AmountLimits {
        min: 0.001,
        max: 0.002,
    };
    world
}

fn settle(world: &mut World) {
    world.pass();
    world.advance(CONSOLIDATE_SETTLE_MS + 500.0);
    world.pass();
}

fn assert_amounts(sent: Vec<f64>, expected: &[f64]) {
    assert_eq!(sent.len(), expected.len(), "{sent:?}");
    assert!(
        sent.iter().zip(expected).all(|(a, b)| (a - b).abs() < 1e-9),
        "{sent:?}"
    );
}

// TS: "never takes over a Full stop that was in the slot…", its WOO, BloFin and OKX rows (TEAL-939)
#[test]
fn leaves_the_side_to_the_traders_whole_stop_on_one_whole_stop_venues() {
    for venue in ["woo", "blofin", "okx", "okxdemo", "okxeu", "okxeudemo"] {
        for (price, warned) in [(55_000.0, true), (59_000.0, false)] {
            let mut world = world_on(venue, 0.002, vec![slot_stop("theirs", price)]);
            for _ in 0..4 {
                world.pass();
                world.advance(15_000.0);
            }
            assert!(world.sent.is_empty(), "{venue} {price}: {:?}", world.sent);
            assert_eq!(!world.warnings().is_empty(), warned, "{venue} {price}");
        }
    }
}

// TS: "keeps warning on OKX of the trader's whole stop past the max loss once an add fills"
#[test]
fn okx_keeps_warning_of_the_traders_stop_once_an_add_fills() {
    let theirs = slot_stop("theirs", 55_000.0);
    let mut world = world_on("okx", 0.002, vec![theirs.clone()]);
    for _ in 0..3 {
        world.pass();
        world.advance(15_000.0);
    }
    assert_eq!(world.warnings().len(), 1);
    world.clear();
    world.positions = vec![long(0.003)];
    world.set_orders(vec![theirs, sized("add", 0.001, 58_000.0)]);
    settle(&mut world);
    assert!(world.sent.is_empty(), "{:?}", world.sent);
    assert!(
        !world
            .events
            .iter()
            .any(|event| matches!(event, Event::ClearWarning { .. }))
    );
}

// TS: "still protects the position beside the trader's trailing stop" (OKX lists it at size 0)
#[test]
fn okx_places_its_stop_beside_the_traders_trailing_stop() {
    for venue in ["okx", "okxdemo"] {
        let trailing = Order {
            order_type: OrderType::TrailingStopLoss,
            ..slot_stop("7_tsl", 59_000.0)
        };
        let mut world = world_on(venue, 0.002, vec![trailing.clone()]);
        for _ in 0..4 {
            world.pass();
            if !world.placed().is_empty() {
                world.set_orders(vec![trailing.clone(), slot_stop("stop", 58_000.0)]);
            }
            world.advance(15_000.0);
        }
        assert_eq!(world.placed(), vec![(58_000.0, 0.0)], "{venue}");
        assert!(world.amends().is_empty() && world.cancelled().is_empty());
    }
}

/// TEAL-1317: once the listed one of a cross and an isolated position closes, OKX's engine lists the other in
/// its place, so the side is never seen flat. OKX drops the closed one's stop, at once or a moment later.
#[test]
fn okx_covers_the_position_that_takes_a_closed_ones_place() {
    for stop_goes_late in [false, true] {
        let mut world = world_on("okx", 1.0, Vec::new());
        world.pass();
        world.set_orders(vec![slot_stop("stop", 58_000.0)]);
        world.pass();
        assert_eq!(world.placed(), vec![(58_000.0, 0.0)]);
        world.clear();
        world.venue = Box::new(|action, _| SendResult::Done {
            ids: match action {
                Action::PlaceStop { .. } => vec!["next".into()],
                _ => Vec::new(),
            },
        });
        let mut other = long(0.4);
        other.position.entry_price = 62_000.0;
        world.positions = vec![other];
        world.pricing.price.set(61_000.0);
        if stop_goes_late {
            world.pass();
            world.advance(1_000.0);
        }
        world.set_orders(Vec::new());
        for _ in 0..6 {
            world.pass();
            if !world.placed().is_empty() {
                world.set_orders(vec![slot_stop("next", 61_000.0)]);
            }
            world.advance(15_000.0);
        }
        assert_eq!(world.placed(), vec![(61_000.0, 0.0)], "{stop_goes_late}");
    }
}

// TS: "knows the whole stop it placed on BloFin, and moves it"
#[test]
fn blofin_knows_the_whole_stop_it_placed_by_its_row_id() {
    let mut world = world_on("blofin", 0.002, Vec::new());
    world.pass();
    assert_eq!(world.placed(), vec![(58_000.0, 0.0)]);
    world.set_orders(vec![slot_stop("stop__stop_loss", 58_000.0)]);
    world.pass();
    world.pricing.price.set(59_000.0);
    world.pass();
    assert_eq!(
        world.amends(),
        vec![("stop__stop_loss".into(), Some(59_000.0), None)]
    );
    assert_eq!(world.placed().len(), 1);
}

// TS: "does not claim a trader stop at the price of a new whole stop on %s"
#[test]
fn never_claims_a_traders_stop_at_the_price_of_the_one_sent() {
    for venue in ["woo", "blofin"] {
        let mut world = world_on(venue, 0.002, Vec::new());
        world.pass();
        let theirs = Rc::new(slot_stop("trader-whole", 58_000.0));
        world.orders = vec![Rc::clone(&theirs)];
        world.pass();
        assert!(
            !world
                .state
                .owns_auto_stop(&theirs, &world.orders, ACCOUNT, world.now),
            "{venue}"
        );
        assert_eq!(world.placed().len(), 1, "{venue}");
    }
}

// TS: "waits on %s for the trader's stop to come back with its take profit"
#[test]
fn waits_for_the_traders_stop_to_come_back() {
    for venue in ["woo", "blofin"] {
        let mut world = world_on(venue, 0.002, vec![slot_stop("theirs", 59_000.0)]);
        world.pass();
        world.set_orders(Vec::new());
        world.pass();
        world.advance(PUT_BACK_MS - 1.0);
        world.pass();
        assert!(world.placed().is_empty(), "{venue}");
        world.advance(1.0);
        world.pass();
        assert_eq!(world.placed().len(), 1, "{venue}");
    }
}

// TEAL-939: a whole stop would cancel the trader's whole take profit, so the side gets a sized one,
// and a whole one again once that take profit is gone
#[test]
fn places_a_sized_stop_beside_the_traders_whole_take_profit() {
    for venue in ["woo", "blofin"] {
        let mut world = world_on(venue, 0.002, vec![whole_take_profit()]);
        world.pass();
        assert_eq!(world.placed(), vec![(58_000.0, 0.002)], "{venue}");
        world.clear();
        world.set_orders(vec![sized("own", 0.002, 58_000.0)]);
        world.advance(WHOLE_PENDING_MS);
        world.pass();
        assert_eq!(world.placed(), vec![(58_000.0, 0.0)], "{venue}");
        assert!(world.cancelled().is_empty(), "{venue}: placed first");
    }
}

// TEAL-1002: the whole stop replacing a sized one there is a first stop too. The sized one still
// showing must not start its wait over each pass, or it would never go out
#[test]
fn a_whole_stop_replacing_a_sized_one_waits_once_for_its_read() {
    for venue in ["woo", "blofin"] {
        let mut world = world_on(venue, 0.002, vec![sized("own", 0.002, 58_000.0)]);
        world.maintainer = MaintainerState::default().reading_before_first_stop();
        let waited = wait_for_the_stop(&mut world, FIRST_STOP_LOOK_MS + 100.0);
        assert!(
            (FIRST_STOP_READ_WAIT_MS..FIRST_STOP_READ_WAIT_MS + 700.0).contains(&waited),
            "{venue}: {waited}"
        );
        assert_eq!(reads(&world), [1, 1], "{venue}: one read, asked twice");
        assert_eq!(world.placed(), vec![(58_000.0, 0.0)], "{venue}");
    }
}

// an old whole stop the side no longer needs still shows beside its sized one: it neither ends the
// wait nor starts it over, so a read that never covers still costs 3 s once
#[test]
fn a_showing_unneeded_stop_does_not_start_the_read_over() {
    for venue in ["woo", "blofin"] {
        let orders = vec![sized("own", 0.001, 58_000.0), stop("late", 56_000.0)];
        let mut world = world_on(venue, 0.002, orders);
        world.maintainer = MaintainerState::default().reading_before_first_stop();
        let late = side_entry(K, "late");
        world.maintainer.set_unneeded(&late, Unneeded::default());
        let waited = wait_for_the_stop(&mut world, FIRST_STOP_LOOK_MS + 100.0);
        assert!(
            (FIRST_STOP_READ_WAIT_MS..FIRST_STOP_READ_WAIT_MS + 700.0).contains(&waited),
            "{venue}: {waited}"
        );
        assert!(world.maintainer.is_unneeded(&late), "{venue}");
        assert_eq!(reads(&world), [1, 1], "{venue}: one read, asked twice");
        assert_eq!(world.placed(), vec![(58_000.0, 0.0)], "{venue}");
        let waits = world.events.iter().filter_map(|event| match event {
            Event::FirstStopUnproven { read, waited, .. } => Some((*read, *waited)),
            _ => None,
        });
        assert_eq!(waits.collect::<Vec<_>>(), [(1, true)], "{venue}");
    }
}

// TEAL-959: a refused whole stop does not hold the side once a sized one is what it needs
#[test]
fn blofin_ends_its_slot_hold_for_a_sized_stop() {
    let mut world = world_on("blofin", 0.002, Vec::new());
    world.venue = Box::new(|action, orders| match action {
        Action::PlaceStop { amount: 0.0, .. } => SendResult::Failed {
            message: "TP/SL orders for the entire position are already set.".into(),
            may_have_taken_effect: false,
            fields: FailureFields {
                venue_code: Some("102114".into()),
                ..Default::default()
            },
        },
        other => ok_venue(other, orders),
    });
    world.pass();
    assert!(world.maintainer.has_blofin_stop_slot_hold());
    world.set_orders(vec![whole_take_profit()]);
    world.pass();
    assert_eq!(world.placed(), vec![(58_000.0, 0.0), (58_000.0, 0.002)]);
    assert!(!world.maintainer.has_blofin_stop_slot_hold());
}

// TS: "keeps its sized stop on BloFin at the position's size beside the trader's whole stop"
#[test]
fn blofin_resizes_its_sized_stop_beside_the_traders_whole_stop() {
    let own = Order {
        id: "own__stop_loss".into(),
        ..sized("own", 0.002, 58_000.0)
    };
    let mut world = world_on("blofin", 0.003, vec![own, slot_stop("theirs", 57_000.0)]);
    world.pass();
    assert_eq!(
        world.amends(),
        vec![("own__stop_loss".into(), None, Some(0.003))]
    );
    assert!(world.placed().is_empty() && world.cancelled().is_empty());
}

// TS: "beside a take profit in the same order on BloFin" (TEAL-1571): the two share one size, and the
// trader's own whole stop keeps ours a sized one
fn blofin_pair_world(held: f64, mut orders: Vec<Order>) -> World {
    orders.push(slot_stop("theirs", 57_000.0));
    world_on("blofin", held, orders)
}

#[test]
fn blofin_never_resizes_a_stop_that_shares_its_order_with_a_take_profit() {
    // an add: the missing part gets a stop of its own
    let mut world = blofin_pair_world(0.003, pair(0.001, 58_000.0));
    world.pass();
    // once the other stop is known to be the trader's
    world.advance(OWNERSHIP_GIVE_UP_MS + 500.0);
    world.pass();
    assert_eq!(world.placed(), vec![(58_000.0, 0.002)]);
    assert!(world.amends().is_empty() && world.cancelled().is_empty());
    // a partial close: reduce-only, so it stays as it is
    let mut world = blofin_pair_world(0.001, pair(0.002, 58_000.0));
    settle_often(&mut world);
    assert!(world.sent.is_empty(), "{:?}", world.sent);
}

/// XRP-USDT as BloFin lists it: a contract is 100 coins, the step 0.01 contract, the minimum 1 coin.
#[test]
fn blofin_counts_the_missing_part_in_contracts() {
    let orders = pair(9.0, 58_000.0);
    let mut world = blofin_pair_world(18.0, orders);
    world.market.contract_size = Some(100.0);
    world.market.precision.amount = 0.01;
    world.amount_limits = AmountLimits {
        min: 1.0,
        max: 100_000.0,
    };
    world.native.insert("7__stop_loss".into(), 0.09);
    world.pass();
    world.advance(OWNERSHIP_GIVE_UP_MS + 500.0);
    world.pass();
    assert_amounts(
        world.placed().iter().map(|(_, amount)| *amount).collect(),
        &[0.09],
    );
    assert!(world.amends().is_empty() && world.cancelled().is_empty());
}

#[test]
fn blofin_resizes_only_the_stop_of_its_own_beside_a_shared_one() {
    for (held, to) in [(0.004, 0.003), (0.002, 0.001)] {
        let mut orders = vec![sized("5", 0.002, 58_000.0)];
        orders.extend(pair(0.001, 58_000.0));
        let mut world = blofin_pair_world(held, orders);
        world.pass();
        if world.amends().is_empty() {
            // made smaller only once the position stays smaller
            world.advance(CONSOLIDATE_SETTLE_MS + 500.0);
            world.pass();
        }
        assert_eq!(world.amends(), vec![("5".into(), None, Some(to))], "{held}");
        assert!(world.placed().is_empty() && world.cancelled().is_empty());
    }
}

#[test]
fn blofin_gives_the_missing_part_its_own_stop_after_two_clear_refusals() {
    let mut orders = vec![sized("5", 0.002, 58_000.0)];
    orders.extend(pair(0.001, 58_000.0));
    let mut world = blofin_pair_world(0.004, orders);
    world.venue = Box::new(|action, orders| match action {
        Action::Amend { .. } => fail("amend refused"),
        _ => ok_venue(action, orders),
    });
    world.pass();
    assert!(world.placed().is_empty());
    for _ in 0..4 {
        world.advance(2_500.0);
        world.pass();
    }
    // once the other stop is known to be the trader's
    world.advance(OWNERSHIP_GIVE_UP_MS + 500.0);
    world.pass();
    assert_eq!(world.amends().len(), 2);
    assert_amounts(
        world.placed().iter().map(|(_, amount)| *amount).collect(),
        &[0.001],
    );
    assert!(world.cancelled().is_empty());
}

#[test]
fn blofin_keeps_a_shared_stop_beside_its_own_whole_one() {
    let mut orders = pair(0.002, 58_000.0);
    orders.push(Order {
        client_order_id: sized("5", 0.0, 58_000.0).client_order_id,
        ..slot_stop("5__stop_loss", 58_000.0)
    });
    let mut world = world_on("blofin", 0.003, orders);
    settle_often(&mut world);
    assert!(world.sent.is_empty(), "{:?}", world.sent);
}

/// A pair, a stop of our own and the trader's resting on a flat side: nothing says this host ever saw the
/// position, as after a restart. `flat` is the exchange's own answer.
fn blofin_closed_world(flat: bool) -> World {
    let mut orders = pair(0.001, 58_000.0);
    orders.push(sized("9", 0.002, 58_000.0));
    let mut world = blofin_pair_world(0.0, orders);
    world.positions = Vec::new();
    world.venue = Box::new(move |action, orders| match action {
        Action::ReadPosition { .. } if !flat => fail("open"),
        _ => ok_venue(action, orders),
    });
    world.pass();
    assert!(world.sent.is_empty(), "{:?}", world.sent);
    world
}

fn position_reads(world: &World) -> usize {
    let read = |action: &&Action| matches!(action, Action::ReadPosition { .. });
    world.sent.iter().filter(read).count()
}

#[test]
fn blofin_cancels_its_own_stops_left_after_a_close() {
    let mut world = blofin_closed_world(true);
    settle(&mut world);
    assert_eq!(position_reads(&world), 1);
    let mut cancelled = world.cancelled();
    cancelled.sort();
    // the trader's take profit and whole stop stay: the venue takes off only the stop's half
    assert_eq!(cancelled, ["7__stop_loss", "9"]);
    settle(&mut world);
    assert_eq!((position_reads(&world), world.cancelled().len()), (1, 2));
    assert!(world.placed().is_empty() && world.amends().is_empty());
}

#[test]
fn blofin_cancels_nothing_on_a_side_the_exchange_does_not_prove_flat() {
    let mut world = blofin_closed_world(false);
    settle(&mut world);
    assert_eq!(position_reads(&world), 1);
    // asked again later, and still nothing is cancelled
    for _ in 0..3 {
        world.advance(60_000.0);
        world.pass();
    }
    assert!(position_reads(&world) > 1);
    assert!(world.cancelled().is_empty() && world.placed().is_empty());
}

#[test]
fn blofin_cancels_nothing_after_a_close_it_need_not() {
    // BloFin removed them itself
    let mut world = blofin_closed_world(true);
    world.set_orders(Vec::new());
    settle(&mut world);
    assert!(world.sent.is_empty(), "{:?}", world.sent);
    // open again at once
    let mut world = blofin_closed_world(true);
    world.positions = vec![long(0.003)];
    settle(&mut world);
    assert!(world.cancelled().is_empty());
    // the stop of an entry that still waits is that entry's
    let entry = Order {
        id: "7".into(),
        side: OrderSide::Buy,
        order_type: OrderType::Limit,
        reduce_only: false,
        ..untagged(sized("7", 0.002, 59_000.0))
    };
    let mut world = world_on("blofin", 0.0, vec![entry, pair(0.002, 58_000.0).remove(0)]);
    world.positions = Vec::new();
    settle_often(&mut world);
    assert!(world.cancelled().is_empty(), "{:?}", world.sent);
}

#[test]
fn blofin_moves_a_shared_stop_by_its_price_alone() {
    let mut world = blofin_pair_world(0.002, pair(0.002, 57_500.0));
    world.pass();
    assert_eq!(
        world.amends(),
        vec![("7__stop_loss".into(), Some(58_000.0), None)]
    );
}

// TS: "a stop that rests with a fixed size on %s" (TEAL-1535): a unified Bitget account gets auto stop
// loss's stop with the size held when it was sent
const BITGET: [&str; 3] = ["bitget", "bitgetusdc", "bitgetinverse"];

/// A stop of ours and the trader's take profit from one order, which share one size there.
fn pair(size: f64, price: f64) -> Vec<Order> {
    let mut own = sized("7", size, price);
    own.id = "7__stop_loss".into();
    let mut target = untagged(sized("7", size, 70_000.0));
    target.id = "7__take_profit".into();
    target.order_type = OrderType::TakeProfit;
    vec![own, target]
}

fn settle_often(world: &mut World) {
    for _ in 0..4 {
        settle(world);
    }
}

#[test]
fn bitget_gives_the_missing_part_its_own_stop_beside_a_shared_one() {
    for venue in BITGET {
        let mut world = world_on(venue, 0.003, pair(0.001, 58_000.0));
        settle(&mut world);
        assert_eq!(world.placed(), vec![(58_000.0, 0.002)], "{venue}");
        assert!(world.amends().is_empty() && world.cancelled().is_empty());
    }
}

#[test]
fn bitget_never_resizes_or_cancels_a_shared_stop() {
    for venue in BITGET {
        // larger than the position, and where it should be
        let mut world = world_on(venue, 0.001, pair(0.002, 58_000.0));
        settle_often(&mut world);
        assert!(world.sent.is_empty(), "{venue}: {:?}", world.sent);
        // the newest of two: only the stop of our own is made smaller
        let mut orders = vec![sized("5", 0.002, 58_000.0)];
        orders.extend(pair(0.001, 58_000.0));
        let mut world = world_on(venue, 0.002, orders);
        settle(&mut world);
        assert_eq!(world.amends(), vec![("5".into(), None, Some(0.001))]);
        assert!(world.placed().is_empty() && world.cancelled().is_empty());
        // farther than a stop of our own that covers the position
        let mut orders = vec![sized("5", 0.001, 58_000.0)];
        orders.extend(pair(0.002, 57_000.0));
        let mut world = world_on(venue, 0.001, orders);
        settle_often(&mut world);
        assert!(world.sent.is_empty(), "{venue}: {:?}", world.sent);
    }
}

#[test]
fn bitget_moves_a_shared_stop_by_its_price_while_it_fits() {
    for venue in BITGET {
        let mut world = world_on(venue, 0.002, pair(0.002, 57_000.0));
        world.pass();
        assert_eq!(
            world.amends(),
            vec![("7__stop_loss".into(), Some(58_000.0), None)]
        );
    }
}

#[test]
fn bitget_places_its_own_stop_beside_a_shared_one_it_cannot_move() {
    for venue in BITGET {
        let mut world = world_on(venue, 0.001, pair(0.002, 57_000.0));
        world.pass();
        assert_eq!(world.placed(), vec![(58_000.0, 0.001)], "{venue}");
        assert!(world.amends().is_empty() && world.cancelled().is_empty());
    }
}

#[test]
fn bitget_gives_the_missing_part_its_own_stop_after_two_clear_refusals() {
    for venue in BITGET {
        let mut world = world_on(venue, 0.003, vec![sized("101", 0.001, 58_000.0)]);
        world.venue = Box::new(|action, orders| match action {
            Action::Amend { .. } => fail("amend refused"),
            _ => ok_venue(action, orders),
        });
        world.pass();
        assert_eq!(world.amends().len(), 1);
        assert!(world.placed().is_empty());
        for _ in 0..4 {
            world.advance(2_500.0);
            world.pass();
        }
        assert_eq!(world.amends().len(), 2, "{venue}");
        assert_eq!(world.placed(), vec![(58_000.0, 0.002)], "{venue}");
        assert!(world.cancelled().is_empty());
    }
}

#[test]
fn bitget_grows_a_sized_stop_where_it_rests() {
    for venue in BITGET {
        let mut world = world_on(venue, 0.002, vec![sized("101", 0.001, 58_000.0)]);
        world.pass();
        assert_eq!(world.amends(), vec![("101".into(), None, Some(0.002))]);
        assert!(world.placed().is_empty() && world.cancelled().is_empty());
    }
}

#[test]
fn bitget_leaves_stops_that_cover_the_position_together() {
    for venue in BITGET {
        let own = vec![sized("101", 0.001, 58_000.0), sized("102", 0.002, 58_000.0)];
        let mut world = world_on(venue, 0.003, own);
        settle(&mut world);
        assert!(world.sent.is_empty(), "{venue}: {:?}", world.sent);
    }
}

#[test]
fn bitget_shrinks_a_sized_stop_once_the_position_stays_smaller() {
    for venue in BITGET {
        let mut world = world_on(venue, 0.001, vec![sized("101", 0.002, 58_000.0)]);
        world.pass();
        assert!(world.sent.is_empty(), "{venue}: {:?}", world.sent);
        settle(&mut world);
        assert_eq!(world.amends(), vec![("101".into(), None, Some(0.001))]);
        assert!(world.placed().is_empty() && world.cancelled().is_empty());
    }
}

#[test]
fn bitget_moves_a_stop_with_its_new_size_after_the_position_shrank() {
    for venue in BITGET {
        let mut world = world_on(venue, 0.001, vec![sized("101", 0.002, 57_000.0)]);
        world.pass();
        assert_eq!(
            world.amends(),
            vec![("101".into(), Some(58_000.0), Some(0.001))]
        );
        assert!(world.placed().is_empty() && world.cancelled().is_empty());
    }
}

#[test]
fn bitget_leaves_a_whole_stop_to_follow_by_itself() {
    for venue in BITGET {
        let mut world = world_on(venue, 0.005, vec![full("101", 58_000.0)]);
        settle(&mut world);
        assert!(world.sent.is_empty(), "{venue}: {:?}", world.sent);
    }
}

#[test]
fn bitget_never_touches_the_traders_sized_stop_or_counts_it() {
    for venue in BITGET {
        let theirs = untagged(sized("theirs", 0.002, 58_500.0));
        let mut world = world_on(venue, 0.002, vec![theirs, sized("101", 0.001, 58_000.0)]);
        world.pass();
        assert_eq!(world.amends(), vec![("101".into(), None, Some(0.002))]);
        assert!(world.placed().is_empty() && world.cancelled().is_empty());
    }
}

// TS: "counts the parts together and leaves them alone" (TEAL-961)
#[test]
fn woo_counts_the_parts_of_a_split_stop_as_one() {
    let mut world = woo_parts(0.005, &[("101", 0.002), ("102", 0.002), ("103", 0.001)]);
    settle(&mut world);
    assert!(world.sent.is_empty(), "{:?}", world.sent);
    assert!(world.warnings().is_empty());
}

// TS: "grows a part that has room within the max lot"
#[test]
fn woo_grows_a_part_with_room() {
    let mut world = woo_parts(0.006, &[("101", 0.002), ("102", 0.002), ("103", 0.001)]);
    world.pass();
    assert_eq!(placed_ids(&world), vec!["103".to_owned()]);
    let amounts = world.amends().into_iter().filter_map(|(_, _, size)| size);
    assert_amounts(amounts.collect(), &[0.002]);
    assert!(world.placed().is_empty());
}

// TS: "places a new part for growth no part has room for…", "…at least one lot and at most the max lot"
#[test]
fn woo_places_a_new_part_within_the_lot_limits() {
    for (contracts, expected) in [(0.007, 0.001), (0.0065, 0.001), (0.01, 0.002)] {
        let mut world = woo_parts(contracts, &[("101", 0.002), ("102", 0.002), ("103", 0.002)]);
        world.pass();
        world.pass(); // on its way: no second one
        assert!(world.amends().is_empty());
        let amounts = world.placed().into_iter().map(|(_, size)| size);
        assert_amounts(amounts.collect(), &[expected]);
    }
}

// TS: "keeps a trader stop that matches a sent growth part by size and trigger trader-owned"
#[test]
fn woo_owns_only_the_part_its_answer_named() {
    let mut world = woo_parts(0.007, &[("101", 0.002), ("102", 0.002), ("103", 0.002)]);
    world.pass();
    let theirs = Rc::new(untagged(sized("trader-part", 0.001, 58_000.0)));
    world.orders.push(Rc::clone(&theirs));
    world.pass();
    let sent = Rc::new(untagged(sized("stop", 0.001, 58_000.0)));
    world.orders.push(Rc::clone(&sent));
    world.pass();
    let owns = |order| {
        world
            .state
            .owns_auto_stop(order, &world.orders, ACCOUNT, world.now)
    };
    assert!(owns(&sent) && !owns(&theirs));
    assert_eq!(world.placed().len(), 1);
}

// TS: "shrinks the newest part to the position once the picture settles, never below it"
#[test]
fn woo_shrinks_the_newest_part_once_settled() {
    let mut world = woo_parts(0.005, &[("101", 0.002), ("102", 0.002), ("103", 0.002)]);
    world.pass();
    assert!(world.sent.is_empty());
    settle(&mut world);
    assert_eq!(placed_ids(&world), vec!["103".to_owned()]);
    let amounts = world.amends().into_iter().filter_map(|(_, _, size)| size);
    assert_amounts(amounts.collect(), &[0.001]);
    assert!(world.cancelled().is_empty());
}

// TS: "cancels a whole part the shrunk position no longer needs"
#[test]
fn woo_cancels_a_part_the_position_no_longer_needs() {
    let mut world = woo_parts(0.004, &[("101", 0.002), ("102", 0.002), ("103", 0.002)]);
    settle(&mut world);
    assert_eq!(world.cancelled(), vec!["103".to_owned()]);
    assert!(world.amends().is_empty());
}

/// Three parts on WOO or Bitrue, the newest nearer the market: near enough to stay for good, or held from loosening.
fn parts_with_the_newest_nearer(venue: &str, contracts: f64, nearer: f64) -> World {
    let mut world = woo_parts(contracts, &[("101", 0.002), ("102", 0.002)]);
    world.exchange = venue.into();
    world.orders.push(Rc::new(sized("103", 0.002, nearer)));
    world.maintainer.hold_loosening(K, world.now);
    world
}

// a part goes only while others at least as near the market cover the position without it
#[test]
fn a_nearer_part_is_never_cancelled_for_farther_ones() {
    for venue in ["woo", "bitrue"] {
        for nearer in [58_020.0, 58_500.0] {
            let mut world = parts_with_the_newest_nearer(venue, 0.004, nearer);
            settle(&mut world);
            assert_eq!(world.cancelled(), vec!["102".to_owned()], "{venue}");
            assert!(world.amends().is_empty(), "{venue}");
        }
    }
}

#[test]
fn woo_shrinks_the_farthest_part_before_a_nearer_one() {
    for nearer in [58_020.0, 58_500.0] {
        let mut world = parts_with_the_newest_nearer("woo", 0.005, nearer);
        settle(&mut world);
        assert_eq!(placed_ids(&world), vec!["102".to_owned()]);
        let amounts = world.amends().into_iter().filter_map(|(_, _, size)| size);
        assert_amounts(amounts.collect(), &[0.001]);
        assert!(world.cancelled().is_empty());
    }
}

#[test]
fn a_part_whose_row_is_not_resting_is_no_cover() {
    let mut world = woo_parts(0.004, &[("101", 0.002), ("103", 0.002)]);
    world.orders.push(Rc::new(Order {
        status: OrderStatus::Updating,
        ..sized("102", 0.002, 58_000.0)
    }));
    settle(&mut world);
    assert!(world.cancelled().is_empty());
}

/// A surplus part on a host that reads orders, its reads standing as `answer` says.
fn surplus_with_reads(answer: OrdersRead) -> World {
    let mut world = woo_parts(0.004, &[("101", 0.002), ("102", 0.002), ("103", 0.002)]);
    world.maintainer = MaintainerState::default().reading_before_first_stop();
    world.orders_read = Box::new(move |_| answer);
    world
}

// TEAL-1525: a connection that died unseen leaves the list as it was
#[test]
fn a_surplus_stop_goes_only_once_a_read_asked_for_then_covers() {
    let mut world = surplus_with_reads(OrdersRead::Pending);
    settle(&mut world);
    assert!(world.cancelled().is_empty());
    assert_eq!(reads(&world).len(), 1);
    assert!(world.maintainer.awaits_orders_read());
    world.orders_read = Box::new(|_| OrdersRead::Covers);
    world.advance(FIRST_STOP_LOOK_MS);
    world.pass();
    assert_eq!(world.cancelled(), vec!["103".to_owned()]);
    assert_eq!(reads(&world).len(), 1);
    assert!(!world.maintainer.awaits_orders_read());
}

#[test]
fn a_surplus_stop_stays_when_the_read_shows_the_other_one_gone() {
    let mut world = surplus_with_reads(OrdersRead::Pending);
    settle(&mut world);
    world.orders_read = Box::new(|_| OrdersRead::Covers);
    world.orders.retain(|o| o.id != "102");
    settle(&mut world);
    settle(&mut world);
    assert!(world.cancelled().is_empty());
}

#[test]
fn a_surplus_stop_waits_longer_each_time_its_read_never_lands() {
    let mut world = surplus_with_reads(OrdersRead::Pending);
    let mut asked_at = Vec::new();
    for _ in 0..120 {
        let before = reads(&world).len();
        world.pass();
        if reads(&world).len() > before {
            asked_at.push(world.now);
        }
        world.advance(500.0);
    }
    assert!(world.cancelled().is_empty());
    let waits = asked_at.windows(2).map(|at| at[1] - at[0]);
    let waits: Vec<f64> = waits.filter(|wait| *wait > 5_000.0).collect();
    assert!(waits.len() >= 2, "{waits:?}");
    assert!(waits.windows(2).all(|pair| pair[1] > pair[0]), "{waits:?}");
}

// the engine says so itself: today's checks decide there
#[test]
fn a_surplus_stop_goes_without_a_read_where_none_can_be_proven() {
    let mut world = surplus_with_reads(OrdersRead::Unprovable);
    settle(&mut world);
    assert_eq!(world.cancelled(), vec!["103".to_owned()]);
    assert!(reads(&world).is_empty());
}

// TS: "backs off a refused growth part instead of sending it every pass"
#[test]
fn woo_backs_off_a_refused_growth_part() {
    let mut world = woo_parts(0.007, &[("101", 0.002), ("102", 0.002), ("103", 0.002)]);
    world.venue = Box::new(|_, _| fail("WOO quantity is outside lot limits"));
    for delay in [10_000.0, 20_000.0, 40_000.0] {
        let sent = world.placed().len();
        world.pass();
        assert_eq!(world.placed().len(), sent + 1);
        world.advance(delay - 1.0);
        world.pass();
        assert_eq!(world.placed().len(), sent + 1, "held for {delay}");
        world.advance(1.0);
    }
    // still short: its warning stays up through the backoff
    assert_eq!(world.warnings().len(), 1);
    assert!(
        !world
            .events
            .iter()
            .any(|event| matches!(event, Event::ClearWarning { .. }))
    );
}

// TS: "places a whole stop once the take profit is gone, then drops every part"; a refused part
// never holds that whole stop back
#[test]
fn woo_replaces_the_parts_with_a_whole_stop_once_the_take_profit_goes() {
    let mut world = woo_parts(0.007, &[("101", 0.002), ("102", 0.002), ("103", 0.002)]);
    world.venue = Box::new(|_, _| fail("refused"));
    world.pass();
    world.venue = Box::new(ok_venue);
    world.clear();
    world.orders.remove(0);
    world.pass();
    assert_eq!(world.placed(), vec![(58_000.0, 0.0)]);
    world.orders.push(Rc::new(slot_stop("stop", 58_000.0)));
    settle(&mut world);
    assert_eq!(
        world.cancelled(),
        vec!["101".to_owned(), "102".to_owned(), "103".to_owned()]
    );
}

// TEAL-933: an out-of-date order list cancels and shrinks nothing
#[test]
fn never_consolidates_on_an_out_of_date_order_list() {
    let mut world = woo_parts(0.003, &[("101", 0.002), ("102", 0.002), ("103", 0.002)]);
    world.orders_stale = true;
    settle(&mut world);
    settle(&mut world);
    assert!(world.sent.is_empty(), "{:?}", world.sent);
}

// TEAL-1060: the stop the engine placed again with the trader's take profit is still maintained;
// OKX leaves ours in place under its id
#[test]
fn keeps_moving_its_whole_stop_once_a_take_profit_joins_it() {
    for (venue, id, again) in [
        ("woo", "slot", "89"),
        ("blofin", "91__stop_loss", "92__stop_loss"),
        ("okx", "slot", "slot"),
    ] {
        let own = slot_stop(id, 57_000.0);
        let mut world = world_on(venue, 0.002, vec![own]);
        world.state.remember_own_auto_stop(id, ACCOUNT, world.now);
        let beside = world.state.own_stop_beside_new_take_profit(
            ACCOUNT,
            venue,
            &world.orders,
            SYMBOL,
            PositionSide::Long,
            (0.0, false),
            world.now,
        );
        assert_eq!(beside.is_some(), venue != "okx");
        world.set_orders(vec![whole_take_profit(), slot_stop(again, 57_000.0)]);
        // before the answer names it, the row reads as the trader's
        world.pass();
        assert_eq!(world.sent.is_empty(), venue != "okx", "{venue}");
        if let Some(own) = beside {
            let answer = ["88".to_owned(), "89".to_owned(), "92".to_owned()];
            world
                .state
                .note_own_stop_placed_again(ACCOUNT, venue, &own, &answer, world.now);
            world.pass();
        }
        assert_eq!(world.amends(), [(again.to_owned(), Some(58_000.0), None)]);
        assert!(world.placed().is_empty(), "{venue}");
    }
}

// TS: "tries again at once on the reconnect after a long outage…" and "tries a growth part refused
// offline again at once on the reconnect"
#[test]
fn tries_a_stop_refused_offline_again_at_once_on_the_reconnect() {
    let first = || world_on("woo", 0.002, Vec::new());
    let part = || woo_parts(0.007, &[("101", 0.002), ("102", 0.002), ("103", 0.002)]);
    for (what, make) in [
        ("first stop", &first as &dyn Fn() -> World),
        ("growth part", &part),
    ] {
        for offline in [true, false] {
            let mut world = make();
            world.venue = Box::new(|_, _| fail("refused"));
            assert!(!world.reconnect(!offline, false));
            for _ in 0..4 {
                world.pass();
                world.advance(world.recheck().unwrap() + 100.0);
            }
            world.pass();
            world.clear();
            world.venue = Box::new(ok_venue);
            world.advance(1_000.0);
            world.pass();
            assert!(world.sent.is_empty(), "{what}: backed off");

            assert!(
                !world.reconnect(true, true),
                "{what}: the list is out of date"
            );
            assert_eq!(world.reconnect(true, false), offline, "{what}");
            assert!(!world.reconnect(true, false), "{what}: once");
            world.pass();
            assert_eq!(world.placed().len(), usize::from(offline), "{what}");
        }
    }
}

/// A world whose max loss is 1% of a balance not read yet.
fn unread_balance() -> World {
    let mut world = World::new();
    world.state.mode.max_loss = MaxLoss::PercentOfAdjustedBalance { value: 1.0 };
    world.balance_loaded = false;
    world
}

// TEAL-1039: an unread balance prices a percentage max loss as 0
#[test]
fn an_unread_balance_prices_places_and_moves_nothing_until_it_loads() {
    for orders in [Vec::new(), vec![stop("a", 57_000.0)]] {
        let mut world = unread_balance();
        let places = orders.is_empty();
        world.set_orders(orders);
        world.pricing.committed_loss.set(Some(0.0));
        let frozen = world.state.frozen().clone();
        world.pass();
        world.pass();
        assert!(world.sent.is_empty(), "{:?}", world.sent);
        assert_eq!(
            world.state.frozen(),
            &frozen,
            "no max loss is frozen from it"
        );
        world.balance_loaded = true;
        world.pass();
        if places {
            assert_eq!(world.placed().len(), 1, "{:?}", world.sent);
        } else {
            assert_eq!(world.amends().len(), 1, "{:?}", world.sent);
        }
    }
}

#[test]
fn a_fixed_or_frozen_max_loss_needs_no_balance() {
    let mut world = unread_balance();
    world.state.mode.max_loss = MaxLoss::Amount { value: 100.0 };
    world.pass();
    assert!(!world.amends().is_empty(), "a fixed amount");

    let mut world = unread_balance();
    world.balance_loaded = true;
    world.pricing.committed_loss.set(Some(0.0));
    world.set_orders(vec![stop("a", 58_000.0)]);
    world.pass();
    assert!(world.sent.is_empty(), "already in place: {:?}", world.sent);
    world.balance_loaded = false;
    world.pricing.price.set(58_500.0);
    world.pass();
    assert_eq!(world.amends().len(), 1, "the open trade's frozen max loss");
}

#[test]
fn a_balance_lost_mid_pass_ends_it() {
    let mut world = unread_balance();
    world.balance_loaded = true;
    let mut pass = SidePass::new(ACCOUNT, SYMBOL, PositionSide::Long, K, M);
    assert!(
        world.plan(&mut pass).is_none(),
        "the side has a stop to keep"
    );
    world.balance_loaded = false;
    let step = world.step(|pass, ctx| pass.next(ctx), &mut pass);
    assert!(matches!(step, PassStep::Finished), "{step:?}");
}

// TEAL-1039: a side open at turn-on with its balance unread is nobody's until it is judged
#[test]
fn a_pending_side_is_untouched_until_judged_or_flat() {
    let pending = serde_json::json!({ACCOUNT: {SYMBOL: {"long": "pending"}}});
    let mut world = World::new();
    world.state.set_auto_stop_excluded(&pending);
    world.pass();
    assert!(world.sent.is_empty(), "loaded, but not judged");
    // judged within its max loss: the settings drop the mark
    world.state.set_auto_stop_excluded(&serde_json::json!({}));
    world.pass();
    assert!(!world.amends().is_empty());

    let mut world = World::new();
    world.state.set_auto_stop_excluded(&pending);
    world.positions = Vec::new();
    world.positions_complete = false;
    world.pass();
    assert!(
        world
            .state
            .is_auto_stop_exclusion_pending(ACCOUNT, SYMBOL, PositionSide::Long),
        "not proven flat"
    );
    world.positions_complete = true;
    world.pass();
    world.positions = vec![long(1.0)];
    world.pass();
    assert!(
        !world.amends().is_empty(),
        "the next trade is auto stop loss's"
    );
}

/// Every write, or warning, the one-whole-stop venues' rules lead to (TEAL-959), as a world about
/// to make it at 1% of a loaded balance.
fn one_whole_stop_worlds() -> Vec<(&'static str, World)> {
    let own = Order {
        id: "own__stop_loss".into(),
        ..sized("own", 0.002, 58_000.0)
    };
    let full = [("101", 0.002), ("102", 0.002), ("103", 0.002)];
    let mut worlds = vec![
        ("okx whole", world_on("okx", 0.002, Vec::new())),
        ("blofin whole", world_on("blofin", 0.002, Vec::new())),
        ("woo whole", world_on("woo", 0.002, Vec::new())),
        (
            "blofin sized",
            world_on("blofin", 0.002, vec![whole_take_profit()]),
        ),
        (
            "woo sized",
            world_on("woo", 0.002, vec![whole_take_profit()]),
        ),
        (
            "blofin resize",
            world_on("blofin", 0.003, vec![own, slot_stop("theirs", 57_000.0)]),
        ),
        ("woo grow", woo_parts(0.005, &full[..2])),
        ("woo new part", woo_parts(0.007, &full)),
        ("woo shrink", woo_parts(0.005, &full)),
        ("woo cancel", woo_parts(0.004, &full)),
        (
            "okx trader stop",
            world_on("okx", 0.002, vec![slot_stop("theirs", 55_000.0)]),
        ),
    ];
    for (_, world) in &mut worlds {
        world.state.mode.max_loss = MaxLoss::PercentOfAdjustedBalance { value: 1.0 };
    }
    worlds
}

/// Long enough for every wait, a trader's stop proven not auto stop loss's own included.
fn look(world: &mut World) {
    for _ in 0..4 {
        world.pass();
        world.advance(15_000.0);
    }
}

fn acted(world: &World) -> bool {
    !world.sent.is_empty() || !world.warnings().is_empty()
}

// TEAL-1039 on the paths TEAL-959 added: nothing is sent, resized, cancelled or warned of
#[test]
fn one_whole_stop_venues_wait_for_the_balance_and_the_judgement() {
    for (case, mut world) in one_whole_stop_worlds() {
        world.balance_loaded = false;
        look(&mut world);
        assert!(!acted(&world), "{case}: {:?}", world.sent);
        world.balance_loaded = true;
        look(&mut world);
        assert!(acted(&world), "{case}: once loaded");
    }
    for (case, mut world) in one_whole_stop_worlds() {
        world
            .state
            .set_auto_stop_excluded(&json!({ACCOUNT: {SYMBOL: {"long": "pending"}}}));
        look(&mut world);
        assert!(!acted(&world), "{case}: {:?}", world.sent);
        world.state.set_auto_stop_excluded(&json!({}));
        look(&mut world);
        assert!(acted(&world), "{case}: once judged");
    }
    // lost once the side was planned, before its first write
    for (case, mut world) in one_whole_stop_worlds() {
        let mut pass = SidePass::new(ACCOUNT, SYMBOL, PositionSide::Long, K, M);
        assert!(world.plan(&mut pass).is_none(), "{case}");
        world.balance_loaded = false;
        let step = world.step(|pass, ctx| pass.next(ctx), &mut pass);
        assert!(matches!(step, PassStep::Finished), "{case}: {step:?}");
    }
}

// TEAL-1058: NaN or infinity is no reading, so it waits as an unread balance does; 0 or less is one
#[test]
fn a_balance_that_is_no_finite_number_waits_as_an_unread_one() {
    for orders in [Vec::new(), vec![stop("a", 57_000.0)]] {
        for balance in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut world = unread_balance();
            world.balance_loaded = true;
            world.adjusted_balance = balance;
            world.set_orders(orders.clone());
            world.pricing.committed_loss.set(Some(0.0));
            let frozen = world.state.frozen().clone();
            look(&mut world);
            assert!(world.sent.is_empty(), "{balance}: {:?}", world.sent);
            assert_eq!(world.state.frozen(), &frozen, "{balance}");
            world.adjusted_balance = 10_000.0;
            world.pass();
            assert_eq!(world.sent.len(), 1, "{balance}: {:?}", world.sent);
        }
        for balance in [0.0, -50.0] {
            let mut world = unread_balance();
            world.balance_loaded = true;
            world.adjusted_balance = balance;
            world.set_orders(orders.clone());
            world.pass();
            assert_eq!(world.sent.len(), 1, "{balance} is a reading");
        }
    }
    let mut fixed = unread_balance();
    fixed.state.mode.max_loss = MaxLoss::Amount { value: 100.0 };
    fixed.adjusted_balance = f64::NAN;
    fixed.pass();
    assert!(!fixed.sent.is_empty(), "a fixed amount needs no balance");
}

fn none_for(reason: AutoStopNoneReason) -> AutoStopOrRefused {
    AutoStopOrRefused::None(crate::types::AutoStopNone {
        reason,
        blocked_by: None,
        min_stop_distance_percent: None,
    })
}

/// A resident's world: the long was open at turn-on with its balance unread, which has loaded since.
fn resident_with_pending() -> World {
    let mut world = World::new();
    world.state = world.state.resident();
    world.set_orders(Vec::new());
    world
        .state
        .set_auto_stop_excluded(&json!({ACCOUNT: {SYMBOL: {"long": "pending"}}}));
    world
}

// TEAL-1043: a resident judges a pending side as the turn-on would, once it knows enough to
#[test]
fn a_resident_judges_a_pending_side_only_on_what_it_knows() {
    use AutoStopNoneReason as Reason;
    let pending = |world: &World| {
        world
            .state
            .is_auto_stop_exclusion_pending(ACCOUNT, SYMBOL, PositionSide::Long)
    };
    // unknown is no verdict
    type Unknown = fn(&mut World);
    let unknowns: [(&str, Unknown); 5] = [
        ("positions out of date", |world| {
            world.positions_stale = true;
        }),
        ("price, costs or positions", |world| {
            *world.pricing.answer.borrow_mut() = Some(Box::new(|_| none_for(Reason::Unknown)));
        }),
        ("balance not loaded", |world| {
            world.state.mode.max_loss = MaxLoss::PercentOfAdjustedBalance { value: 1.0 };
            world.balance_loaded = false;
        }),
        ("balance not finite", |world| {
            world.state.mode.max_loss = MaxLoss::PercentOfAdjustedBalance { value: 1.0 };
            world.adjusted_balance = f64::NAN;
        }),
        ("position not read", |world| {
            world.positions = vec![long(f64::NAN)];
        }),
    ];
    for (case, unknown) in unknowns {
        let mut world = resident_with_pending();
        unknown(&mut world);
        look(&mut world);
        assert!(pending(&world), "{case}");
        assert!(world.sent.is_empty(), "{case}: {:?}", world.sent);
        if std::mem::take(&mut world.positions_stale) {
            world.pass();
            assert!(!pending(&world), "judged on the first current list");
        }
    }
    // past: excluded, and never taken over once the price recovers
    for reason in [Reason::PastMaxLoss, Reason::NoFit] {
        let mut world = resident_with_pending();
        *world.pricing.answer.borrow_mut() = Some(Box::new(move |_| none_for(reason)));
        world.pass();
        *world.pricing.answer.borrow_mut() = None;
        look(&mut world);
        assert!(world.sent.is_empty(), "{:?}", world.sent);
        assert!(
            world
                .state
                .is_auto_stop_excluded(ACCOUNT, SYMBOL, PositionSide::Long)
        );
    }
    // within: taken over in the same pass, and said once
    let mut world = resident_with_pending();
    world.pass();
    assert_eq!(world.placed().len(), 1);
    look(&mut world);
    let judged = world
        .events
        .iter()
        .filter(|event| matches!(event, Event::JudgedPending { past: false, .. }));
    assert_eq!(judged.count(), 1);
}

const CLOID: &str = "0x74736173000000000000000000000001";

/// An own resting entry of `status` and its stop, as `exchange`'s engine lists them (TEAL-1076).
fn entry_with_stop(exchange: &str, status: OrderStatus, at: f64) -> [Order; 2] {
    let tag = match exchange {
        "hyperliquid" => CLOID,
        _ => "tsaslentryaaaaaaaaaaaa",
    };
    let resting = Order {
        status,
        ..entry("e1", Some(tag))
    };
    let stop = match exchange {
        // no parent: KuCoin's names the entry in its id, Hyperliquid's names none
        "kucoin" | "hyperliquid" => Order {
            id: if exchange == "kucoin" {
                "e1__stop_loss".into()
            } else {
                "77".into()
            },
            client_order_id: Some(tag.into()),
            ..sized("", 0.001, at)
        },
        _ => leg("e1__stop_loss", "e1", at),
    };
    [resting, stop]
}

fn entry_stop_warning() -> RuntimeMessage {
    messages::auto_move_failed(
        SYMBOL,
        PositionSide::Long,
        58_000.0,
        Param::reason(messages::auto_attached_move_unsupported().into()),
    )
}

const RESTING: [OrderStatus; 4] = [
    OrderStatus::Open,
    OrderStatus::Creating,
    OrderStatus::Updating,
    OrderStatus::Canceling,
];

// TEAL-1076: an entry's stop is never the position's, whatever the entry is doing
#[test]
fn a_side_gets_its_own_stop_beside_a_resting_entrys() {
    for exchange in ["hyperliquid", "kucoin", "bitrue", "coinbase"] {
        for status in RESTING {
            let mut world = World::new();
            world.exchange = exchange.into();
            world.set_orders(entry_with_stop(exchange, status, 57_000.0).into());
            world.pass();
            assert_eq!(world.placed().len(), 1, "{exchange} {status:?}");
            assert_eq!(world.sent.len(), 1, "{exchange} {status:?}");
            assert_eq!(world.warnings(), vec![entry_stop_warning()], "{exchange}");
        }
    }
}

#[test]
fn the_sides_own_stop_moves_and_the_entrys_is_left_alone() {
    for (exchange, status) in ["hyperliquid", "kucoin"]
        .into_iter()
        .flat_map(|exchange| RESTING.map(|status| (exchange, status)))
    {
        let mut world = World::new();
        world.exchange = exchange.into();
        let [resting, attached] = entry_with_stop(exchange, status, 57_000.0);
        world.set_orders(vec![resting, attached.clone(), stop("own", 57_000.0)]);
        world.venue = listing_venue();
        world.pass();
        assert!(!world.sent.is_empty(), "{exchange} {status:?}");
        assert!(world.sent.iter().all(|action| match action {
            Action::Amend { order, .. } => order.id == "own",
            Action::Cancel { orders } => orders.iter().all(|o| o.id == "own"),
            Action::PlaceStop { amount, .. } => *amount == 0.0,
            Action::Pause { .. } | Action::ReadOrders { .. } | Action::ReadPosition { .. } => false,
        }));
        assert_eq!(world.warnings(), vec![entry_stop_warning()]);
    }
}

// the entry's stop at the auto price or nearer risks nothing more: nothing is said, and consolidation leaves it
#[test]
fn an_entrys_stop_at_the_auto_price_is_quiet_and_never_consolidated() {
    for exchange in ["hyperliquid", "kucoin"] {
        let mut world = World::new();
        world.exchange = exchange.into();
        let [resting, attached] = entry_with_stop(exchange, OrderStatus::Canceling, 58_000.0);
        world.set_orders(vec![resting, attached, stop("own", 58_000.0)]);
        for _ in 0..3 {
            world.pass();
            world.advance(CONSOLIDATE_SETTLE_MS + 100.0);
        }
        assert!(world.sent.is_empty(), "{exchange}: {:?}", world.sent);
        assert!(world.warnings().is_empty());
    }
}

// once the entry is gone its stop is the side's like any other
#[test]
fn a_filled_entrys_stop_is_consolidated_into_the_sides_own() {
    for exchange in ["hyperliquid", "kucoin"] {
        let mut world = World::new();
        world.exchange = exchange.into();
        let [_, attached] = entry_with_stop(exchange, OrderStatus::Open, 58_000.0);
        let id = attached.id.clone();
        world.set_orders(vec![attached, stop("own", 58_000.0)]);
        world.pass();
        world.advance(CONSOLIDATE_SETTLE_MS + 100.0);
        world.pass();
        assert_eq!(world.cancelled(), vec![id], "{exchange}");
    }
}

/// A whole stop as KuCoin's engine lists it: by its id alone, without our client order id (TEAL-1543).
fn kucoin_whole_stop(id: &str, price: f64) -> Order {
    Order {
        close: Some(true),
        ..untagged(stop(id, price))
    }
}

/// A KuCoin long with three whole stops of ours at `prices`, oldest first, and the trader's own one.
fn three_whole_stops_and_the_traders(prices: [f64; 3]) -> World {
    let mut world = World::new();
    world.exchange = "kucoin".into();
    world.state.set_stored_owned(
        &json!({ "ids": { ACCOUNT: { "101": 1, "102": 1, "103": 1 } }, "fresh": true }),
    );
    let ours = ["101", "102", "103"].into_iter().zip(prices);
    world.set_orders(
        ours.chain([("100", 57_000.0)])
            .map(|(id, price)| kucoin_whole_stop(id, price))
            .collect(),
    );
    let mut lists = listing_venue();
    world.venue = Box::new(move |action, orders| {
        if let Action::Cancel { orders: gone } = action {
            orders.retain(|row| !gone.iter().any(|order| order.id == row.id));
        }
        lists(action, orders)
    });
    world
}

// TEAL-1543: three whole stops of ours the list hid until now: one stays, and the trader's is never touched
#[test]
fn surplus_whole_stops_on_kucoin_are_reduced_to_one() {
    for prices in [
        [58_000.0, 58_000.0, 58_000.0],
        // each placed at the price of its time: farther than the one wanted now, nearer, and both
        [57_900.0, 57_950.0, 57_920.0],
        [58_100.0, 58_050.0, 58_080.0],
        [57_950.0, 58_100.0, 57_900.0],
    ] {
        let mut world = three_whole_stops_and_the_traders(prices);
        for _ in 0..4 {
            settled_pass(&mut world);
        }
        let mut left: Vec<_> = world
            .orders
            .iter()
            .map(|order| (order.id.as_str(), order.price))
            .collect();
        left.sort_by_key(|(id, _)| *id);
        assert_eq!(
            left,
            [("100", 57_000.0), ("101", 58_000.0)],
            "{prices:?}: {:?}",
            world.sent
        );
        assert!(world.placed().is_empty(), "{prices:?}");
        assert!(!placed_ids(&world).contains(&"100".to_owned()));
    }
}

/// A KuCoin long maintained by a server, whose whole stop `stop` was just placed and is listed.
fn just_placed_on_a_server() -> World {
    just_placed(MaintainerState::arriving_by_id(), OrdersRead::Unprovable)
}

fn just_placed(maintainer: MaintainerState, read: OrdersRead) -> World {
    let mut world = World::new();
    world.exchange = "kucoin".into();
    world.maintainer = maintainer;
    world.state.mark_auto_stop_ownership_fresh();
    world.orders_read = Box::new(move |_| read);
    world.set_orders(Vec::new());
    round_and_pass(&mut world);
    assert_eq!(world.placed(), vec![(58_000.0, 0.0)]);
    world.set_orders(vec![kucoin_whole_stop("stop", 58_000.0)]);
    world.advance(1_000.0);
    round_and_pass(&mut world);
    assert_eq!(world.placed().len(), 1);
    world
}

// TEAL-1543: no second stop because the list loses the one just placed, and a side still bare afterwards gets one
#[test]
fn a_whole_stop_the_list_loses_right_after_placing_is_not_placed_twice() {
    // the web page asks for no such read, so what it says of one holds nothing up (TEAL-1537)
    let on_a_page = just_placed(MaintainerState::default(), OrdersRead::Pending);
    for mut world in [just_placed_on_a_server(), on_a_page] {
        world.set_orders(Vec::new());
        for _ in 0..8 {
            world.advance(1_000.0);
            round_and_pass(&mut world);
            assert_eq!(world.placed().len(), 1, "{}", world.now - T0);
        }
        assert!(world.recheck().is_some_and(|left| left <= 1_000.0));
        world.advance(1_000.0);
        round_and_pass(&mut world);
        assert_eq!(world.placed().len(), 2);
    }
}

#[test]
fn a_whole_stop_the_list_shows_again_is_the_sides_own() {
    let mut world = just_placed_on_a_server();
    world.set_orders(Vec::new());
    world.advance(1_000.0);
    round_and_pass(&mut world);
    world.set_orders(vec![kucoin_whole_stop("stop", 58_000.0)]);
    for _ in 0..15 {
        world.advance(1_000.0);
        round_and_pass(&mut world);
    }
    assert_eq!(world.sent.len(), 1, "{:?}", world.sent);
}

// what is known to be gone is replaced at once: one listed as ended, one a read can prove, one of a closed position
#[test]
fn a_whole_stop_known_to_be_gone_is_replaced_at_once() {
    type Gone = fn(&mut World);
    let cases: [(&str, Gone); 3] = [
        ("ended", |world| {
            world.set_orders(vec![Order {
                status: OrderStatus::Canceled,
                ..kucoin_whole_stop("stop", 58_000.0)
            }]);
        }),
        ("provable", |world| {
            world.set_orders(Vec::new());
            world.orders_read = Box::new(|_| OrdersRead::Covers);
        }),
        ("closed", |world| {
            world.set_orders(Vec::new());
            world.positions = Vec::new();
            round_and_pass(world);
            world.positions = vec![long(1.0)];
        }),
    ];
    for (case, gone) in cases {
        let mut world = just_placed_on_a_server();
        gone(&mut world);
        world.advance(1_000.0);
        round_and_pass(&mut world);
        assert_eq!(world.placed().len(), 2, "{case}");
    }
}

// only a stop KuCoin accepted with its ID starts that wait: after a refusal or no answer the usual rules decide
#[test]
fn a_refused_or_unanswered_whole_stop_starts_no_wait_for_a_lost_one() {
    let answered = |answer: fn() -> SendResult| {
        let mut world = World::new();
        world.exchange = "kucoin".into();
        world.maintainer = MaintainerState::arriving_by_id();
        world.state.mark_auto_stop_ownership_fresh();
        world.orders_read = Box::new(|_| OrdersRead::Unprovable);
        world.set_orders(Vec::new());
        world.venue = Box::new(move |action, orders| match action {
            Action::PlaceStop { .. } => answer(),
            other => ok_venue(other, orders),
        });
        round_and_pass(&mut world);
        assert_eq!(world.placed(), vec![(58_000.0, 0.0)]);
        world
    };
    let accepted = || SendResult::Done {
        ids: vec!["stop".into()],
    };
    assert_eq!(answered(accepted).maintainer.sent_whole.len(), 1);

    let unanswered = || SendResult::Failed {
        message: "timed out".into(),
        may_have_taken_effect: true,
        fields: Default::default(),
    };
    assert!(answered(unanswered).maintainer.sent_whole.is_empty());

    let mut refused = answered(|| fail("refused"));
    assert!(refused.maintainer.sent_whole.is_empty());
    refused.venue = Box::new(ok_venue);
    for _ in 0..11 {
        refused.advance(1_000.0);
        round_and_pass(&mut refused);
    }
    assert_eq!(refused.placed().len(), 2);
}

/// BloFin's own part-filled entry `e1` and its stop, whose move the venue answers with entry `e2`.
fn replaced_blofin_entry(own: bool) -> World {
    let mut world = World::new();
    world.exchange = "blofin".into();
    let part_filled = Order {
        filled: 0.0004,
        remaining: 0.0006,
        ..entry("e1", None)
    };
    let attached = leg("e1__stop_loss", "e1", 57_000.0);
    if own {
        world
            .state
            .remember_own_auto_stop_entries(&["e1".into()], ACCOUNT, T0);
    } else {
        // the trader's entry, whose stop alone was handed to Auto SL
        world
            .state
            .remember_own_auto_stop(&attached.id, ACCOUNT, T0);
    }
    world.set_orders(vec![part_filled, attached, stop("own", 58_000.0)]);
    world.venue = Box::new(|action, orders| match action {
        Action::Amend { .. } => SendResult::Done {
            ids: vec!["e2".into()],
        },
        other => ok_venue(other, orders),
    });
    world.pass();
    assert_eq!(moves_of(&world, "e1__stop_loss"), 1);
    world.clear();
    world
}

/// The order BloFin leaves when an entry fills, naming the entry where it gives the link.
fn blofin_stop_of(parent: Option<&str>, price: f64) -> Order {
    Order {
        parent_id: parent.map(str::to_owned),
        amount: 0.001,
        remaining: 0.001,
        extra: Some(OrderExtra {
            stop_scope: Some(crate::types::OrderStopScope::Standalone),
            conditional_order_price: None,
            filled_in_placement_units: None,
        }),
        ..untagged(stop("t1", price))
    }
}

fn settle_consolidation(world: &mut World) {
    for _ in 0..3 {
        world.pass();
        world.advance(CONSOLIDATE_SETTLE_MS + 100.0);
    }
}

// TEAL-1292: BloFin moves a part-filled entry's stop by placing the entry again under a new id
#[test]
fn a_replaced_entrys_stop_is_consolidated_once_it_fills() {
    let mut world = replaced_blofin_entry(true);
    world.set_orders(vec![
        blofin_stop_of(Some("e2"), 58_000.0),
        stop("own", 58_000.0),
    ]);
    world.orders_stale = true;
    settle_consolidation(&mut world);
    assert!(world.cancelled().is_empty(), "an out-of-date list");
    world.orders_stale = false;
    settle_consolidation(&mut world);
    assert_eq!(world.cancelled().first().map(String::as_str), Some("t1"));
    assert!(!world.cancelled().contains(&"own".to_owned()));
}

#[test]
fn a_stop_not_proven_to_come_from_an_own_entry_stays() {
    for (own, parent) in [
        (true, None),
        (true, Some("another-entry")),
        // an entry that was never Auto SL's does not become its own by being replaced
        (false, Some("e2")),
    ] {
        let mut world = replaced_blofin_entry(own);
        world.set_orders(vec![
            blofin_stop_of(parent, 58_000.0),
            stop("own", 58_000.0),
        ]);
        settle_consolidation(&mut world);
        assert!(world.sent.is_empty(), "{own} {parent:?}: {:?}", world.sent);
    }
}

// Bybit's engine moves an entry's stop: its refusal is said only once the side's own stop is done
#[test]
fn a_refused_entry_stop_move_waits_for_the_sides_own_stop() {
    let refuse_entry = |action: &Action, orders: &mut Vec<Rc<Order>>| match action {
        Action::Amend { order, .. } if order.id == "e1__stop_loss" => fail("entry stop refused"),
        other => ok_venue(other, orders),
    };
    for own in [false, true] {
        let mut world = World::new();
        world.venue = Box::new(refuse_entry);
        let mut orders: Vec<Order> = entry_with_stop("bybit", OrderStatus::Open, 57_000.0).into();
        if own {
            orders.push(stop("own", 57_000.0));
        }
        world.set_orders(orders);
        world.pass();
        assert_eq!(world.sent.len(), 2);
        assert_eq!(world.placed().len(), usize::from(!own));
        assert_eq!(world.amends().iter().any(|(id, _, _)| id == "own"), own);
        assert_eq!(world.warnings().len(), 1);
        assert!(world.warnings()[0].text.contains("entry stop refused"));
        assert_eq!(retries(&mut world), vec![2_000.0]);
    }
}

const PART_FILLED: &str =
    "you cannot modify TakeProfitX and StopLossX as this order in PartiallyFilled status";

/// A Bybit long whose resting entry is part-filled: the venue refuses the entry's stop with `refusal`.
fn part_filled_entry(refusal: impl Fn() -> SendResult + 'static) -> World {
    let mut world = World::new();
    world.venue = Box::new(move |action, orders| match action {
        Action::Amend { order, .. } if order.id == "e1__stop_loss" => refusal(),
        other => ok_venue(other, orders),
    });
    let [entry, leg] = entry_with_stop("bybit", OrderStatus::Open, 57_000.0);
    let entry = Order {
        filled: 0.01,
        ..entry
    };
    world.set_orders(vec![entry, leg, stop("own", 57_000.0)]);
    world
}

fn moves_of(world: &World, id: &str) -> usize {
    world.amends().iter().filter(|(of, ..)| of == id).count()
}

// TS: "Bybit's part-filled entry refuses its stop's move (TEAL-1086)"
#[test]
fn a_part_filled_entrys_stop_is_sent_again_only_once_the_entry_changes() {
    let mut world = part_filled_entry(|| fail(PART_FILLED));
    for _ in 0..3 {
        world.pass();
        world.advance(2_000.0);
    }
    assert_eq!(moves_of(&world, "e1__stop_loss"), 1);
    // the side's own stop is still moved, its retry still runs and the refusal stays said
    assert_eq!(moves_of(&world, "own"), 3);
    assert!(
        world
            .warnings()
            .iter()
            .all(|w| w.text.contains(PART_FILLED))
    );
    assert_eq!(retries(&mut world).len(), 3);
    let changes: [fn(&mut Order); 2] = [
        |entry| entry.filled = 0.03,
        |entry| entry.status = OrderStatus::Canceling,
    ];
    for (changed, change) in changes.into_iter().enumerate() {
        change(Rc::make_mut(&mut world.orders[0]));
        let before = moves_of(&world, "e1__stop_loss");
        world.pass();
        world.pass();
        assert_eq!(
            moves_of(&world, "e1__stop_loss") - before,
            1,
            "change {changed}"
        );
    }
}

// TS: "keeps retrying a refusal that can clear by itself"; an unknown answer proves no refusal either
#[test]
fn another_refusal_of_an_entrys_stop_is_sent_again() {
    let unknown = || SendResult::Failed {
        message: PART_FILLED.into(),
        may_have_taken_effect: true,
        fields: FailureFields::default(),
    };
    let limited = || fail("Too many visits. Exceeded the API Rate Limit.");
    for mut world in [part_filled_entry(limited), part_filled_entry(unknown)] {
        world.pass();
        world.pass();
        assert_eq!(moves_of(&world, "e1__stop_loss"), 1, "held");
        world.advance(60_000.0);
        world.pass();
        assert_eq!(moves_of(&world, "e1__stop_loss"), 2);
    }
}

#[test]
fn knows_the_part_filled_refusal_however_it_is_spaced() {
    for said in [
        PART_FILLED,
        "order is Partially Filled",
        "PARTIALLY  FILLED",
    ] {
        assert!(says_part_filled(said), "{said}");
    }
    for said in ["partially closed, then filled", "filled", ""] {
        assert!(!says_part_filled(said), "{said}");
    }
}

// TS: "sends a lost replacement again, with no frame, when another wait $hold". The side has one recheck, so the
// pass a nearer wait ends must ask again for the 10 s wait it returns on.
#[test]
fn a_pass_asks_again_for_every_wait_it_returns_on() {
    let mut world = World::new();
    world.exchange = "hyperliquid".into();
    world.set_orders(vec![sized("a", 1.0, 57_000.0)]);
    world.venue = Box::new(|_, _| SendResult::Failed {
        message: "timed out".into(),
        may_have_taken_effect: true,
        fields: FailureFields::default(),
    });
    world.pass();
    assert_eq!(world.placed().len(), 1);
    world.clear();
    world.advance(4_000.0);
    world.pass();
    assert!(world.sent.is_empty());
    let asked = world.events.iter().filter_map(|event| match event {
        Event::RecheckAfter { delay_ms, .. } => Some(*delay_ms),
        _ => None,
    });
    assert_eq!(asked.fold(f64::INFINITY, f64::min), 6_000.0);
}

// the side's own failure is the one said; an account that changed says nothing
#[test]
fn a_later_error_replaces_the_entry_stops() {
    let world_with = |then: SendResult| {
        let mut world = World::new();
        world.set_orders(entry_with_stop("bybit", OrderStatus::Open, 57_000.0).into());
        world.venue = Box::new(move |action, _| match action {
            Action::Amend { .. } => fail("entry stop refused"),
            _ => then.clone(),
        });
        world.pass();
        world
    };
    let refused = world_with(fail("own stop refused"));
    assert_eq!(refused.warnings().len(), 1);
    assert!(refused.warnings()[0].text.contains("own stop refused"));
    assert!(world_with(SendResult::AccountChanged).warnings().is_empty());
}

/// Coinbase with own stops `(id, size, trigger)` beside a long of `held`.
fn coinbase(maintainer: MaintainerState, held: f64, stops: &[(&str, f64, f64)]) -> World {
    let mut world = World::new();
    world.exchange = "coinbase".into();
    world.maintainer = maintainer;
    world.positions = vec![long(held)];
    let rows = stops.iter().map(|(id, size, at)| sized(id, *size, *at));
    world.set_orders(rows.collect());
    world
}

fn resident() -> MaintainerState {
    MaintainerState::arriving_by_id()
}

fn wrote(world: &World) -> Vec<&'static str> {
    writes(world).into_iter().filter(|w| *w != "wait").collect()
}

// TEAL-1103: the resident places first here too, and cancels only once its list shows the new stop
#[test]
fn a_resident_replaces_a_coinbase_stop_only_once_the_new_one_shows() {
    let mut world = coinbase(resident(), 1.0, &[("old", 1.0, 57_000.0)]);
    world.pass();
    assert_eq!(wrote(&world), ["place"]);
    assert_eq!(world.placed(), [(58_000.0, 1.0)]);
    assert!(
        matches!(&world.sent[0], Action::PlaceStop { replaces: Some(old), .. } if old == "old")
    );
    world.advance(PART_LOOK_MS + 100.0);
    world.pass();
    assert_eq!(wrote(&world), ["place"], "not shown yet");

    let both = vec![sized("old", 1.0, 57_000.0), sized("stop", 1.0, 58_000.0)];
    world.set_orders(both.clone());
    world.orders_stale = true;
    world.pass();
    assert_eq!(
        wrote(&world),
        ["place"],
        "an out-of-date list proves nothing"
    );
    world.orders_stale = false;
    world.pass();
    assert_eq!(wrote(&world), ["place", "cancel"]);
    assert_eq!(world.cancelled(), ["old"]);

    // control: a page, alone on its side, cancels as soon as the new stop is acknowledged
    let mut page = coinbase(MaintainerState::default(), 1.0, &[("old", 1.0, 57_000.0)]);
    page.pass();
    assert_eq!(wrote(&page), ["place", "cancel"]);
}

// the new stop filled, was cancelled or shrank before the old one's cancel: the old one still covers
#[test]
fn a_resident_keeps_a_coinbase_stop_its_replacement_no_longer_covers() {
    for shown in [None, Some(sized("stop", 0.4, 58_000.0))] {
        let mut world = coinbase(resident(), 1.0, &[("old", 1.0, 57_000.0)]);
        world.pass();
        let mut orders = vec![sized("old", 1.0, 57_000.0)];
        orders.extend(shown.clone());
        world.set_orders(orders);
        world.pass();
        assert!(world.cancelled().is_empty(), "{shown:?}");
    }
    // one that never shows is not placed again for the same price and size (TEAL-1087)
    let mut world = coinbase(resident(), 1.0, &[("old", 1.0, 57_000.0)]);
    world.pass();
    for _ in 0..3 {
        world.advance(WHOLE_PENDING_MS + 100.0);
        world.pass();
    }
    assert_eq!(world.placed().len(), 1);
    assert!(world.cancelled().is_empty());
    assert_eq!(world.warnings().len(), 1);
}

#[test]
fn a_grown_coinbase_position_gets_one_more_stop_and_no_amend() {
    let mut world = coinbase(resident(), 1.5, &[("a", 1.0, 58_000.0)]);
    world.pass();
    assert_eq!(world.placed(), [(58_000.0, 0.5)]);
    assert!(matches!(
        &world.sent[0],
        Action::PlaceStop { replaces: None, .. }
    ));
    assert_eq!(wrote(&world), ["place"]);
}

// TEAL-1122: whatever the side holds then, the old stop protects nothing the new one did not close
#[test]
fn a_filled_coinbase_replacement_takes_the_old_stop_at_once() {
    for held in [0.0, 0.3, 1.0] {
        let mut world = coinbase(resident(), 1.0, &[("old", 1.0, 57_000.0)]);
        world.pass();
        // its row never showed before the fill was heard
        world.advance(100.0);
        world.pass();
        assert!(!world.maintainer.note_replacement_filled(K, "other"));
        assert!(world.maintainer.note_replacement_filled(K, "stop"));
        world.positions = if held > 0.0 {
            vec![long(held)]
        } else {
            Vec::new()
        };
        let mut refusals = 1;
        world.venue = Box::new(move |action, orders| match action {
            Action::Cancel { .. } if refusals > 0 => {
                refusals -= 1;
                fail("cancel refused")
            }
            Action::Cancel { .. } => {
                orders.clear();
                ok_venue(action, orders)
            }
            _ => ok_venue(action, orders),
        });
        world.sent.clear();
        world.pass();
        assert_eq!(world.cancelled(), ["old"], "{held}");
        assert_eq!(wrote(&world), ["cancel"], "{held}: nothing beside it");
        let key = if held > 0.0 {
            "trade.enforced-risk-runtime-auto-stop-too-large"
        } else {
            "trade.enforced-risk-runtime-auto-leftover-stop"
        };
        assert_eq!(world.warnings().last().unwrap().key, key);
        world.pass();
        assert_eq!(
            wrote(&world),
            ["cancel"],
            "{held}: it waits before the retry"
        );
        world.advance(MOVE_RETRY_MS + 100.0);
        world.pass();
        assert_eq!(world.cancelled(), ["old", "old"], "{held}");
        world.pass();
        let after = &wrote(&world)[2..];
        assert_eq!(after.len(), usize::from(held > 0.0), "{held}: {after:?}");
    }
}

#[test]
fn a_shrunk_coinbase_position_replaces_its_stop_at_the_new_size() {
    let mut world = coinbase(resident(), 0.4, &[("a", 1.0, 58_000.0)]);
    world.pass();
    assert!(world.sent.is_empty(), "waits for a settled picture");
    world.advance(CONSOLIDATE_SETTLE_MS + 100.0);
    world.pass();
    assert_eq!(world.placed(), [(58_000.0, 0.4)]);
    world.set_orders(vec![
        sized("a", 1.0, 58_000.0),
        sized("stop", 0.4, 58_000.0),
    ]);
    world.pass();
    assert_eq!(world.cancelled(), ["a"]);
    assert!(world.amends().is_empty());
}

// TEAL-1577: a stop never stays larger than the position for want of a price, where none can be amended either
#[test]
fn an_old_price_still_shrinks_a_coinbase_stop_where_it_rests() {
    let mut world = coinbase(resident(), 0.4, &[("a", 1.0, 57_000.0)]);
    world.price_is_old = true;
    world.pass();
    world.advance(CONSOLIDATE_SETTLE_MS + 100.0);
    world.pass();
    assert_eq!(world.placed(), [(57_000.0, 0.4)], "the size alone");
    world.set_orders(vec![
        sized("a", 1.0, 57_000.0),
        sized("stop", 0.4, 57_000.0),
    ]);
    world.pass();
    assert_eq!(world.cancelled(), ["a"]);
    world.set_orders(vec![sized("stop", 0.4, 57_000.0)]);
    world.advance(CONSOLIDATE_SETTLE_MS + 100.0);
    world.pass();
    assert!(world.warnings().is_empty(), "{:?}", world.warnings());
    assert_eq!(world.placed().len(), 1, "nothing moves yet");
    world.price_is_old = false;
    world.pass();
    assert_eq!(world.placed()[1], (58_000.0, 0.4), "the move follows");

    // of several stops, those the smaller position does not need go
    let parts = [("a", 0.6, 57_000.0), ("b", 0.4, 57_000.0)];
    let mut world = coinbase(resident(), 0.4, &parts);
    world.price_is_old = true;
    world.pass();
    world.advance(CONSOLIDATE_SETTLE_MS + 100.0);
    world.pass();
    assert_eq!(world.cancelled(), ["a"]);
    assert!(world.placed().is_empty());
}

/// Passes at an old price until nothing is left to settle.
fn look_on_an_old_price(world: &mut World) {
    world.price_is_old = true;
    for _ in 0..4 {
        world.pass();
        world.advance(CONSOLIDATE_SETTLE_MS + 100.0);
    }
}

// TEAL-1577: of stops at different prices the nearest is kept, whichever has the lowest id
#[test]
fn an_old_price_never_costs_a_shrunk_coinbase_position_its_nearer_stop() {
    for (far, near) in [("a", "b"), ("b", "a")] {
        let parts = [(far, 0.5, 57_000.0), (near, 0.6, 57_500.0)];
        let mut world = coinbase(resident(), 0.5, &parts);
        look_on_an_old_price(&mut world);
        assert_eq!(world.cancelled(), [far], "{near} is nearer");
        let placed = world.placed();
        assert_eq!(placed, [(57_500.0, 0.5)], "then its size follows");
    }
    // the farther one gets smaller where neither can go
    let parts = [("a", 0.6, 57_500.0), ("b", 0.6, 57_000.0)];
    let mut world = coinbase(resident(), 1.0, &parts);
    look_on_an_old_price(&mut world);
    assert_eq!(world.placed()[0], (57_000.0, 0.4));
    // between equal ones the lowest id stays
    let parts = [("b", 0.5, 57_000.0), ("a", 0.5, 57_000.0)];
    let mut world = coinbase(resident(), 0.5, &parts);
    look_on_an_old_price(&mut world);
    assert_eq!(world.cancelled().len(), 1);
}

// TEAL-1577: the whole stop is not at the max loss just because it is compared with itself
#[test]
fn an_old_price_cancels_no_stop_nearer_than_the_whole_one() {
    for venue in ["bybit", "woo", "okx", "hyperliquid", "bitget", "blofin"] {
        let near = || sized("near", 0.4, 57_500.0);
        let mut world = world_on(venue, 1.0, vec![on(venue, "whole", 57_000.0), near()]);
        look_on_an_old_price(&mut world);
        let gone = world.cancelled();
        assert!(!gone.contains(&"near".to_owned()), "{venue}: {gone:?}");
        assert!(!gone.contains(&"whole".to_owned()), "{venue}: {gone:?}");
        // one that rests farther than a stop for the whole position is no loss
        let far = sized("far", 0.4, 56_000.0);
        let mut world = world_on(venue, 1.0, vec![on(venue, "whole", 57_000.0), far]);
        look_on_an_old_price(&mut world);
        let gone = world.cancelled();
        assert!(!gone.contains(&"whole".to_owned()), "{venue}: {gone:?}");
    }
}

// TEAL-1577: what cannot be told apart stays
#[test]
fn an_old_price_cancels_nothing_beside_a_stop_without_a_readable_trigger() {
    let parts = [("a", 1.0, 57_000.0), ("b", 1.0, 0.0)];
    let mut world = coinbase(resident(), 1.0, &parts);
    look_on_an_old_price(&mut world);
    assert!(world.cancelled().is_empty(), "{:?}", world.sent);
}

// TEAL-1577: a move that began at a current price ends only at one, where it lets go of a nearer stop
#[test]
fn a_replacement_listed_after_the_price_grew_old_keeps_the_nearer_old_stop() {
    let mut world = coinbase(resident(), 1.0, &[("old", 1.0, 59_000.0)]);
    world.pass();
    let Some((at, size)) = world.placed().first().copied() else {
        panic!("it moves farther: {:?}", world.sent);
    };
    assert!(at < 59_000.0);
    world.set_orders(vec![sized("old", 1.0, 59_000.0), sized("stop", size, at)]);
    look_on_an_old_price(&mut world);
    assert!(world.cancelled().is_empty(), "{:?}", world.sent);
    world.price_is_old = false;
    world.pass();
    assert_eq!(world.cancelled(), ["old"]);
}

// TEAL-1577: a stop for the part that grew joins the others where they rest
#[test]
fn a_part_added_on_an_old_price_goes_where_the_stop_rests() {
    let mut world = coinbase(resident(), 1.5, &[("a", 1.0, 57_000.0)]);
    world.price_is_old = true;
    world.pass();
    assert_eq!(world.placed(), [(57_000.0, 0.5)]);
    assert!(world.cancelled().is_empty());
}

/// Coinbase refusing every cancel of `old`, with a proven orders read where `proven`.
fn refusing_old(old_at: f64, proven: bool) -> World {
    let mut world = coinbase(MaintainerState::default(), 1.0, &[("old", 1.0, old_at)]);
    world.venue = Box::new(move |action, orders| match action {
        Action::Cancel { orders } if orders[0].id == "old" => fail("cancel refused"),
        Action::ReadOrders { .. } if !proven => fail("no read"),
        Action::PlaceStop { price, amount, .. } => {
            orders.push(Rc::new(sized("stop", *amount, *price)));
            SendResult::Done {
                ids: vec!["stop".into()],
            }
        }
        _ => SendResult::Done { ids: Vec::new() },
    });
    world
}

// TS cancelAgainOrTakeBack: the new stop goes only where a read shows the old one as near
#[test]
fn a_new_coinbase_stop_is_taken_back_only_where_the_old_one_covers_as_tightly() {
    let mut loosened = refusing_old(59_000.0, true);
    loosened.pass();
    assert_eq!(loosened.cancelled(), ["old", "old", "stop"]);
    for (old_at, proven) in [(57_000.0, true), (59_000.0, false)] {
        let mut kept = refusing_old(old_at, proven);
        kept.pass();
        assert_eq!(kept.cancelled(), ["old", "old"], "{old_at} {proven}");
        let warning = &kept.warnings()[0];
        assert_eq!(
            warning.key,
            "trade.enforced-risk-runtime-auto-stop-too-large"
        );
    }
}

// ruling D4: only a side seen open has its leftover stops cancelled, and never a resting entry's
#[test]
fn a_closed_coinbase_side_loses_its_own_stops_and_keeps_a_resting_entrys() {
    let closed = |seen_open: bool, symbol: &str| {
        let mut world = coinbase(resident(), 1.0, &[("own", 1.0, 58_000.0)]);
        world.market.symbol = symbol.into();
        if seen_open {
            world.pass();
        }
        let [entry, child] = entry_with_stop("coinbase", OrderStatus::Open, 57_000.0);
        world.set_orders(vec![sized("own", 1.0, 58_000.0), entry, child]);
        world.positions = Vec::new();
        world.pass();
        assert!(world.sent.is_empty(), "waits for a settled picture");
        world.advance(CONSOLIDATE_SETTLE_MS + 100.0);
        world.orders_stale = true;
        world.pass();
        assert!(world.sent.is_empty(), "an out-of-date list proves nothing");
        world.orders_stale = false;
        world.pass();
        world
    };
    let seen = closed(true, SYMBOL);
    assert_eq!(seen.cancelled(), ["own"]);
    assert!(seen.placed().is_empty());

    let unseen = closed(false, SYMBOL);
    assert!(unseen.sent.is_empty());
    assert_eq!(
        unseen.warnings()[0].key,
        "trade.enforced-risk-runtime-auto-leftover-stop-manual"
    );
    // a perp's reduce-only is enforced, so a stop left there opens nothing
    let perp = closed(false, "BTC_USDC-PERPETUAL");
    assert!(perp.sent.is_empty() && perp.warnings().is_empty());
}

// TEAL-1074: a trader told of one stop could miss the rest
#[test]
fn several_leftover_coinbase_stops_are_counted_and_the_last_is_named() {
    let closed = |seen_open: bool, symbol: &str| {
        let own = [("a", 1.0, 58_000.0), ("b", 2.0, 58_000.0)];
        let mut world = coinbase(resident(), 3.0, &own);
        world.market.symbol = symbol.into();
        world.venue = Box::new(|_, _| fail("cancel refused"));
        if seen_open {
            world.pass();
        }
        world.positions = Vec::new();
        for _ in 0..6 {
            world.pass();
            world.advance(CONSOLIDATE_SETTLE_MS + 100.0);
        }
        world
    };
    let said = |world: &World| -> Vec<(String, String)> {
        let key = |key: &str| key.replace("trade.enforced-risk-runtime-auto-leftover-", "");
        let warnings = world.warnings();
        let said = warnings.iter().map(|w| (key(w.key), w.text.clone()));
        said.collect()
    };
    for (seen_open, key, text) in [
        (
            true,
            "stops",
            "but 2 of its stops are still open (cancel refused) and could",
        ),
        (
            false,
            "stops-manual",
            "but 2 auto stop loss orders are still open and could",
        ),
    ] {
        let mut world = closed(seen_open, SYMBOL);
        let counted = said(&world);
        assert_eq!(counted.len(), 1, "said once, not on every retry");
        assert_eq!(counted[0].0, key);
        assert!(counted[0].1.contains(text), "{}", counted[0].1);
        assert_eq!(world.cancelled().len() > 2, seen_open);

        world.set_orders(vec![sized("b", 2.0, 58_000.0)]);
        for _ in 0..12 {
            world.pass();
            world.advance(CONSOLIDATE_SETTLE_MS + 100.0);
        }
        let named = said(&world);
        assert_eq!(named.len(), 2);
        assert_eq!(named[1].0, key.replace("stops", "stop"));
        assert!(named[1].1.contains("at 58000"), "{}", named[1].1);
    }
    let perp = closed(true, "BTC_USDC-PERPETUAL");
    assert!(perp.cancelled().len() > 2);
    // nothing can open there, and the refusal is told all the same (TEAL-626)
    let told = said(&perp);
    assert_eq!(told.len(), 1, "said once, not on every retry");
    assert!(
        told[0]
            .1
            .contains("is no longer needed but is still open (cancel refused)")
    );
}

/// The engine's words for a stop its cancel found already gone (TEAL-1262), filled, fired or
/// never proven, all read as gone: the cancel is not reported as refused, nor sent again
/// before the orders are read.
#[test]
fn a_cancel_that_found_its_stop_gone_reads_as_gone() {
    use safe_cex_engine::error::{GONE_ORDER_TEXT, already_filled, closed_unconfirmed};
    for error in [
        already_filled(SYMBOL, None),
        already_filled(SYMBOL, Some((2.0, 2.0))),
        closed_unconfirmed(SYMBOL, GONE_ORDER_TEXT, false),
        closed_unconfirmed(SYMBOL, GONE_ORDER_TEXT, true),
    ] {
        assert!(says_order_gone(&error.message), "{}", error.message);
    }
}

fn lifecycle_of(world: &World) -> Vec<(String, String)> {
    of_type(&world.records(), "lifecycle")
        .into_iter()
        .map(|r| {
            let text = |key: &str| r[key].as_str().unwrap_or_default().to_owned();
            (text("event"), text("orderId"))
        })
        .collect()
}

// TEAL-1036: `record_plan` gates its observation on a complete order list, so a stop an out-of-date
// one misses is not gone. The control is the complete list without it.
#[test]
fn a_plan_on_an_out_of_date_list_calls_no_stop_gone() {
    let mut world = World::new();
    world.set_orders(vec![stop("a", 58_000.0)]);
    world.pass();
    world.clear();
    world.orders_stale = true;
    world.set_orders(Vec::new());
    world.pass();
    assert_eq!(lifecycle_of(&world), []);
    world.orders_stale = false;
    world.set_orders(vec![stop("a", 58_000.0)]);
    world.pass();
    assert_eq!(lifecycle_of(&world), [], "it never left");
    world.set_orders(Vec::new());
    world.pass();
    assert_eq!(
        lifecycle_of(&world),
        [("stopGone".to_owned(), "a".to_owned())]
    );
}

// TEAL-1036: an out-of-date order list opens no window and reports none, since it may miss the stop.
// A window already open waits, and is reported once a complete list still shows no stop.
#[test]
fn an_out_of_date_list_opens_and_reports_no_window() {
    let refusing = || {
        let mut world = World::new();
        world.state.mark_auto_stop_ownership_fresh();
        world.set_orders(Vec::new());
        world.venue = Box::new(refused_by_venue);
        world
    };
    let look = |world: &mut World| {
        world.maintainer.check_unprotected(world.now);
        world.events.extend(world.maintainer.take_events());
        of_type(&world.records(), "unprotected")
            .iter()
            .map(|r| r["phase"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let mut world = refusing();
    world.orders_stale = true;
    world.pass();
    world.advance(UNPROTECTED_REPORT_AFTER_MS);
    assert!(look(&mut world).is_empty());

    let mut world = refusing();
    world.pass();
    world.advance(1_000.0);
    world.orders_stale = true;
    world.pass();
    world.advance(UNPROTECTED_REPORT_AFTER_MS);
    assert_eq!(look(&mut world), ["start"], "it may hold one by now");
    assert_eq!(world.maintainer.next_unprotected_overdue(), None);
    world.orders_stale = false;
    world.pass();
    assert_eq!(look(&mut world), ["start", "overdue"]);
}

// TEAL-1036: never silent: once the wait on an out-of-date list is over, that list is all there is, and a
// side it shows with no stop starts its window and is reported.
#[test]
fn a_list_out_of_date_past_its_wait_opens_and_reports_a_window() {
    let mut world = World::new();
    world.state.mark_auto_stop_ownership_fresh();
    world.set_orders(Vec::new());
    world.venue = Box::new(refused_by_venue);
    world.orders_stale = true;
    let look = |world: &mut World| {
        begin_account_round(world);
        world.pass();
        world.maintainer.check_unprotected(world.now);
        world.events.extend(world.maintainer.take_events());
        let records = world.records();
        let windows = of_type(&records, "unprotected");
        let phases = windows
            .iter()
            .map(|r| r["phase"].as_str().unwrap().to_owned());
        phases.collect::<Vec<_>>()
    };
    assert!(look(&mut world).is_empty(), "still waited on");
    world.advance(ORDERS_WAIT_MS);
    assert_eq!(look(&mut world), ["start"]);
    world.advance(UNPROTECTED_REPORT_AFTER_MS);
    assert_eq!(look(&mut world), ["start", "overdue"]);
}

// TEAL-1036: a restarted resident is delivered the ids of its own untagged stops, so it takes none of
// them over. The page keeps the web's record of it.
#[test]
fn a_restarted_resident_takes_over_none_of_its_own_stops() {
    let adopted = |resident: bool| {
        let mut world = World::new();
        world.state = AutoStopState::new(
            mode(),
            &json!({ "ids": { ACCOUNT: { "a": T0 - 1_000.0 } } }),
            &json!({}),
            &json!({}),
        );
        if resident {
            world.state = world.state.resident();
        }
        world.set_orders(vec![untagged(stop("a", 58_000.0))]);
        world.pass();
        lifecycle_of(&world)
    };
    assert_eq!(adopted(true), []);
    assert_eq!(adopted(false), [("adopted".to_owned(), "a".to_owned())]);
}

/// A whole stop or take profit of an Orderly position's pair, as the venue lists it: untagged, under
/// its pair's group.
fn orderly_leg(id: &str, group: &str, price: f64) -> Order {
    let mut leg = untagged(stop(id, price));
    leg.parent_id = Some(group.into());
    leg.extra = Some(OrderExtra {
        stop_scope: Some(crate::types::OrderStopScope::Standalone),
        conditional_order_price: None,
        filled_in_placement_units: None,
    });
    if id.starts_with("tp") {
        leg.order_type = OrderType::TakeProfit;
    }
    leg
}

/// An Orderly resident whose own stop `stop` rests at 58,000 beside `with`.
fn orderly_resident(with: &[Order]) -> World {
    let mut world = World::new();
    world.state = state().resident();
    world.exchange = "woofi".into();
    world.set_orders(Vec::new());
    world.pass();
    assert_eq!(world.placed(), vec![(58_000.0, 0.0)]);
    let mut orders = vec![orderly_leg("stop", "g1", 58_000.0)];
    orders.extend_from_slice(with);
    world.set_orders(orders);
    world.advance(1_000.0);
    world.pass();
    world.clear();
    world
}

/// Lists `orders`, then plans a tighter stop; the stops it moves, having written nothing else.
fn orderly_moves(world: &mut World, orders: &[Order]) -> Vec<String> {
    world.set_orders(orders.to_vec());
    world.advance(1_000.0);
    world.pass();
    world.pricing.price.set(58_500.0);
    world.advance(OWNERSHIP_GIVE_UP_MS + 1_000.0);
    world.pass();
    assert_eq!(world.amends().len(), world.sent.len(), "{:?}", world.sent);
    placed_ids(world)
}

// TEAL-1005: a take profit joining, leaving or changing makes Orderly rebuild the pair, and the
// resident goes on moving its own stop under the new id.
#[test]
fn orderly_resident_moves_its_rebuilt_stop() {
    let rebuilt = orderly_leg("rebuilt", "g2", 58_000.0);
    let before = orderly_leg("tp-1", "g1", 70_000.0);
    let after = orderly_leg("tp-2", "g2", 70_000.0);
    for (with, now) in [
        (vec![], vec![rebuilt.clone(), after.clone()]),
        (vec![before.clone()], vec![rebuilt.clone()]),
        (vec![before.clone()], vec![rebuilt.clone(), after.clone()]),
    ] {
        let mut world = orderly_resident(&with);
        assert_eq!(orderly_moves(&mut world, &now), ["rebuilt"], "{now:?}");
    }

    // the take profit's row may come in a frame of its own, after the stop's or before it
    let mut world = orderly_resident(&[]);
    world.set_orders(vec![rebuilt.clone()]);
    world.advance(1_000.0);
    world.pass();
    assert!(world.sent.is_empty(), "{:?}", world.sent);
    assert_eq!(
        orderly_moves(&mut world, &[rebuilt.clone(), after.clone()]),
        ["rebuilt"]
    );
    let mut world = orderly_resident(&[]);
    world.set_orders(vec![orderly_leg("stop", "g1", 58_000.0), after.clone()]);
    world.advance(1_000.0);
    world.pass();
    assert_eq!(orderly_moves(&mut world, &[rebuilt, after]), ["rebuilt"]);
}

// TEAL-1005: at the resident's own price a stop is still the trader's unless a rebuild explains it.
#[test]
fn orderly_resident_leaves_a_stop_no_rebuild_explains() {
    let theirs = orderly_leg("theirs", "g2", 58_000.0);
    let take_profit = orderly_leg("tp-2", "g2", 70_000.0);
    let pair = [theirs.clone(), take_profit.clone()];

    let mut world = orderly_resident(&[]);
    assert!(
        orderly_moves(&mut world, &pair[..1]).is_empty(),
        "no take profit changed"
    );
    let mut world = orderly_resident(&[]);
    let elsewhere = [orderly_leg("theirs", "g2", 57_990.0), take_profit.clone()];
    assert!(
        orderly_moves(&mut world, &elsewhere).is_empty(),
        "another price"
    );
    let mut world = orderly_resident(std::slice::from_ref(&theirs));
    assert!(
        orderly_moves(&mut world, &pair).is_empty(),
        "listed beside the resident's own"
    );
    let mut world = orderly_resident(&[]);
    world.set_orders(Vec::new());
    world.advance(1_000.0);
    world.venue = Box::new(|_, _| fail("refused"));
    world.pass();
    world.clear();
    world.advance(OWNERSHIP_GIVE_UP_MS);
    assert!(
        orderly_moves(&mut world, &pair).is_empty(),
        "long after the resident's own left"
    );
    let mut world = orderly_resident(&[]);
    let positions = std::mem::take(&mut world.positions);
    world.set_orders(Vec::new());
    world.pass();
    world.positions = positions;
    world.clear();
    assert!(orderly_moves(&mut world, &pair).is_empty(), "another trade");
}

/// The records of stops gone or taken over.
fn gone_or_adopted(world: &World) -> Vec<(String, String)> {
    let mut told = lifecycle_of(world);
    told.retain(|(event, _)| event == "stopGone" || event == "adopted");
    told
}

/// The next frame lists `orders`; how many writes the resident has then sent.
fn orderly_frame(world: &mut World, orders: &[Order]) -> usize {
    world.set_orders(orders.to_vec());
    world.advance(1_000.0);
    world.pass();
    world.sent.len()
}

// TEAL-1005: the venue may list the new stop before the old one leaves. It is still the resident's, told as
// neither gone nor taken over. The control has no take profit to explain a rebuild.
#[test]
fn orderly_resident_follows_a_stop_listed_before_its_own_leaves() {
    let own = orderly_leg("stop", "g1", 58_000.0);
    let rebuilt = orderly_leg("rebuilt", "g2", 58_000.0);
    let before = orderly_leg("tp-1", "g1", 70_000.0);
    let after = orderly_leg("tp-2", "g2", 70_000.0);
    let pair = [rebuilt.clone(), after.clone()];
    for (with, overlap) in [
        (vec![], vec![own.clone(), rebuilt.clone(), after.clone()]),
        (vec![], vec![own.clone(), rebuilt.clone()]),
        (
            vec![before.clone()],
            vec![own.clone(), before.clone(), rebuilt.clone(), after],
        ),
    ] {
        let mut world = orderly_resident(&with);
        assert_eq!(orderly_frame(&mut world, &overlap), 0, "{:?}", world.sent);
        assert_eq!(orderly_moves(&mut world, &pair), ["rebuilt"], "{overlap:?}");
        assert_eq!(gone_or_adopted(&world), []);
    }
    let mut world = orderly_resident(&[]);
    assert_eq!(orderly_frame(&mut world, &[own, rebuilt.clone()]), 0);
    assert!(orderly_moves(&mut world, &[rebuilt]).is_empty());
}

// TEAL-1005: or the old stop leaves first, for a frame with none. A stop placed there would race the
// rebuild and the take profit the trader just set, so none is, and the rebuilt one is followed.
#[test]
fn orderly_resident_places_no_stop_in_the_middle_of_a_rebuild() {
    let before = orderly_leg("tp-1", "g1", 70_000.0);
    let after = orderly_leg("tp-2", "g2", 70_000.0);
    let pair = [orderly_leg("rebuilt", "g2", 58_000.0), after.clone()];
    for (with, between) in [
        (vec![], vec![]),
        (vec![before.clone()], vec![]),
        (vec![before.clone()], vec![before]),
        (vec![], vec![after]),
    ] {
        let mut world = orderly_resident(&with);
        assert_eq!(orderly_frame(&mut world, &between), 0, "{:?}", world.sent);
        assert!(world.recheck().is_some_and(|ms| ms <= PUT_BACK_MS));
        assert_eq!(orderly_frame(&mut world, &between), 0, "{:?}", world.sent);
        assert_eq!(orderly_moves(&mut world, &pair), ["rebuilt"], "{between:?}");
        assert_eq!(gone_or_adopted(&world), []);
    }
}

// TEAL-1005: a side never goes without: once the bounded wait ends with no stop listed, a first one is
// placed, also where every list since was out of date. The old one is then told gone.
#[test]
fn orderly_resident_places_a_stop_when_no_rebuilt_one_shows() {
    for stale in [false, true] {
        let mut world = orderly_resident(&[]);
        world.orders_stale = stale;
        assert_eq!(orderly_frame(&mut world, &[]), 0, "stale {stale}");
        world.advance(PUT_BACK_MS - 1.0);
        world.pass();
        assert!(world.sent.is_empty(), "stale {stale}: {:?}", world.sent);
        world.orders_stale = false;
        world.advance(1.0);
        world.pass();
        assert_eq!(world.placed(), [(58_000.0, 0.0)], "stale {stale}");
        assert_eq!(
            gone_or_adopted(&world),
            [("stopGone".to_owned(), "stop".to_owned())]
        );
    }
}

// TEAL-1005: an out-of-date list, of orders or of positions, settles nothing in the middle of a rebuild:
// no stop is placed on it, and the rebuilt one is followed once a current list shows it, within the 30 s.
#[test]
fn orderly_resident_follows_a_rebuild_across_an_out_of_date_list() {
    let pair = [
        orderly_leg("rebuilt", "g2", 58_000.0),
        orderly_leg("tp-2", "g2", 70_000.0),
    ];
    for of_orders in [true, false] {
        for (waited, followed) in [(1_000.0, true), (OWNERSHIP_GIVE_UP_MS, false)] {
            let mut world = orderly_resident(&[]);
            world.orders_stale = of_orders;
            world.positions_stale = !of_orders;
            assert_eq!(orderly_frame(&mut world, &[]), 0, "orders {of_orders}");
            assert_eq!(orderly_frame(&mut world, &pair), 0, "orders {of_orders}");
            world.advance(waited);
            world.orders_stale = false;
            world.positions_stale = false;
            let moved = orderly_moves(&mut world, &pair);
            assert_eq!(!moved.is_empty(), followed, "orders {of_orders} {waited}");
        }
    }
}

// TEAL-1005: a move refused, or one whose answer was lost, while the pair is rebuilt changes nothing of
// whose the rebuilt stop is, and sends nothing else.
#[test]
fn orderly_resident_follows_a_rebuild_past_a_refused_or_lost_move() {
    let own = orderly_leg("stop", "g1", 58_000.0);
    let pair = [
        orderly_leg("rebuilt", "g2", 58_000.0),
        orderly_leg("tp-2", "g2", 70_000.0),
    ];
    for lost in [false, true] {
        let mut world = orderly_resident(&[]);
        world.venue = Box::new(move |_, _| SendResult::Failed {
            message: "no".into(),
            may_have_taken_effect: lost,
            fields: Default::default(),
        });
        world.pricing.price.set(58_500.0);
        world.advance(OWNERSHIP_GIVE_UP_MS);
        let overlap = [own.clone(), pair[0].clone(), pair[1].clone()];
        assert_eq!(orderly_frame(&mut world, &overlap), 1, "lost {lost}");
        assert_eq!(placed_ids(&world), ["stop"]);
        orderly_frame(&mut world, &pair);
        assert_eq!(world.amends().len(), world.sent.len(), "{:?}", world.sent);
        let (rebuilt, orders) = (Rc::clone(&world.orders[0]), world.orders.clone());
        let owns = |world: &World| {
            world
                .state
                .owns_auto_stop(&rebuilt, &orders, ACCOUNT, world.now)
        };
        assert!(owns(&world), "lost {lost}");
        // and a move of the rebuilt one that fails the same way
        world.advance(OWNERSHIP_GIVE_UP_MS);
        orderly_frame(&mut world, &pair);
        assert!(lost || placed_ids(&world).contains(&"rebuilt".to_owned()));
        assert_eq!(world.amends().len(), world.sent.len(), "{:?}", world.sent);
        assert!(owns(&world), "lost {lost}");
    }
}

// TEAL-1005: a stop that fills takes its position along, so no pass sees the side flat. The round that
// finds nothing on the symbol ends the memory, as does a position that opened again between two looks.
#[test]
fn orderly_resident_forgets_its_stop_with_the_trade() {
    let pair = [
        orderly_leg("theirs", "g2", 58_000.0),
        orderly_leg("tp-2", "g2", 70_000.0),
    ];
    for reopened in [false, true] {
        let mut world = orderly_resident(&[]);
        world.advance(1_000.0);
        if reopened {
            world.positions[0].position.entry_price += 100.0;
        } else {
            let positions = std::mem::take(&mut world.positions);
            world.set_orders(Vec::new());
            begin_account_round(&mut world);
            world.positions = positions;
        }
        assert!(
            orderly_moves(&mut world, &pair).is_empty(),
            "reopened {reopened}"
        );
    }
}

// TEAL-1005: a trader's claim on the rebuilt stop, or on the one it stands for, wins whenever it is
// heard, though its time is before the resident first saw the rebuilt one.
#[test]
fn orderly_resident_yields_a_rebuilt_stop_to_any_claim() {
    let pair = [
        orderly_leg("rebuilt", "g2", 58_000.0),
        orderly_leg("tp-2", "g2", 70_000.0),
    ];
    for claimed in ["rebuilt", "stop"] {
        for heard_first in [true, false] {
            let mut world = orderly_resident(&[]);
            let at = world.now + 1.0;
            if !heard_first {
                world.set_orders(pair.to_vec());
                world.advance(1_000.0);
                world.pass();
                let own = Rc::clone(&world.orders[0]);
                let orders = world.orders.clone();
                assert!(
                    world
                        .state
                        .owns_auto_stop(&own, &orders, ACCOUNT, world.now)
                );
            }
            world
                .state
                .set_stored_owned(&json!({ "disowned": { ACCOUNT: { claimed: at } } }));
            assert!(
                orderly_moves(&mut world, &pair).is_empty(),
                "{claimed} {heard_first}"
            );
            assert!(
                world
                    .state
                    .scoped_own_stops(ACCOUNT)
                    .all(|s| s.id != "rebuilt")
            );
        }
    }
}

// TEAL-1099, NX #12522: a positions list that is out of date proves a side neither open nor flat. What it shows is still
// protected; nothing is loosened, sized down, cancelled or judged from it until a list is current again.
// Every case runs on both sides: a short is the long mirrored at 60,000.
const SIDES: [PositionSide; 2] = [PositionSide::Long, PositionSide::Short];

fn at(side: PositionSide, price: f64) -> f64 {
    match side {
        PositionSide::Long => price,
        PositionSide::Short => 120_000.0 - price,
    }
}

/// `world`, set up for a long, on `side`.
fn on_side(mut world: World, side: PositionSide) -> World {
    if side == PositionSide::Short {
        let turned = world.orders.iter().map(|o| Order {
            side: match o.side {
                OrderSide::Buy => OrderSide::Sell,
                OrderSide::Sell => OrderSide::Buy,
            },
            price: at(side, o.price),
            ..(**o).clone()
        });
        let turned = turned.collect();
        world.set_orders(turned);
        for row in &mut world.positions {
            row.position.side = side;
        }
        let price = at(side, world.pricing.price.get());
        world.pricing.price.set(price);
    }
    world
}

fn pass_side(world: &mut World, side: PositionSide) {
    let (k, m) = match side {
        PositionSide::Long => (K.to_owned(), M.to_owned()),
        PositionSide::Short => (K.replace("long", "short"), M.replace("long", "short")),
    };
    world.pass_on(side, &k, &m);
}

fn out_of_date_world(side: PositionSide, orders: Vec<Order>) -> World {
    let mut world = World::new();
    world.set_orders(orders);
    world.positions_stale = true;
    on_side(world, side)
}

fn begin_account_round(world: &mut World) {
    world.maintainer.begin_account_round(
        &mut world.state,
        ACCOUNT,
        &world.exchange,
        &world.orders,
        &world.positions,
        true,
        &|_| true,
        true,
        world.orders_stale,
        world.positions_stale,
        &|_, _| false,
        world.now,
    );
    let events = world.maintainer.take_events();
    world.events.extend(events);
}

/// A minute of looks: past every settle, hold and backoff a side has.
fn look_for_a_minute(world: &mut World, side: PositionSide) {
    for _ in 0..12 {
        pass_side(world, side);
        world.advance(5_000.0);
    }
}

#[test]
fn an_out_of_date_positions_list_still_places_a_missing_first_stop_at_once() {
    for side in SIDES {
        let mut world = out_of_date_world(side, Vec::new());
        pass_side(&mut world, side);
        assert_eq!(world.placed().len(), 1);
    }
}

#[test]
fn an_out_of_date_positions_list_still_moves_a_stop_nearer_and_none_farther() {
    for side in SIDES {
        let mut world = out_of_date_world(side, vec![stop("a", 57_000.0)]);
        world.pricing.price.set(at(side, 58_000.0));
        pass_side(&mut world, side);
        assert_eq!(
            world.amends(),
            [("a".into(), Some(at(side, 58_000.0)), None)]
        );

        let mut world = out_of_date_world(side, vec![stop("a", 58_000.0)]);
        world.pricing.price.set(at(side, 56_000.0));
        look_for_a_minute(&mut world, side);
        assert!(world.sent.is_empty(), "{:?}", world.sent);
        world.positions_stale = false;
        pass_side(&mut world, side);
        assert_eq!(
            world.amends(),
            [("a".into(), Some(at(side, 56_000.0)), None)]
        );
    }
}

#[test]
fn an_out_of_date_positions_list_grows_a_stop_and_sizes_none_down() {
    for side in SIDES {
        let of = |size: f64| {
            let mut world = out_of_date_world(side, vec![sized("own", size, 58_000.0)]);
            world.exchange = "kraken".into();
            world.pricing.price.set(at(side, 58_000.0));
            world
        };
        let mut world = of(0.5);
        pass_side(&mut world, side);
        assert_eq!(world.amends(), [("own".into(), None, Some(1.0))]);

        let mut world = of(2.0);
        look_for_a_minute(&mut world, side);
        assert!(world.sent.is_empty(), "{:?}", world.sent);
        world.positions_stale = false;
        pass_side(&mut world, side);
        assert_eq!(world.amends(), [("own".into(), None, Some(1.0))]);
    }
}

#[test]
fn an_out_of_date_positions_list_cancels_no_extra_stop() {
    for side in SIDES {
        let mut world = out_of_date_world(
            side,
            vec![full("f", 58_000.0), partial("p1", 0.001, 58_000.0)],
        );
        world.positions[0] = long(0.002);
        world.positions[0].position.side = side;
        look_for_a_minute(&mut world, side);
        assert!(world.sent.is_empty(), "{:?}", world.sent);
        world.positions_stale = false;
        look_for_a_minute(&mut world, side);
        assert!(world.cancelled().iter().all(|id| id == "p1"));
        assert!(!world.cancelled().is_empty());
    }
}

/// Bitrue's `old` stop of 2 at 57,000 on a position of 2, whose replacement at 58,000 was accepted and never listed.
fn missed_replacement(side: PositionSide) -> World {
    let mut world = replacing("bitrue", MaintainerState::default());
    world.positions = vec![long(2.0)];
    world.set_orders(vec![sized("old", 2.0, 57_000.0)]);
    let mut world = on_side(world, side);
    for _ in 0..4 {
        pass_side(&mut world, side);
        world.advance(WHOLE_PENDING_MS + 100.0);
    }
    assert_eq!(world.placed(), [(at(side, 58_000.0), 2.0)]);
    world.clear();
    world.positions[0] = long(1.0);
    world.positions[0].position.side = side;
    world.pricing.price.set(at(side, 58_100.0));
    world
}

#[test]
fn an_out_of_date_positions_list_sizes_no_replacement_down() {
    for side in SIDES {
        for (stale, size) in [(true, 2.0), (false, 1.0)] {
            let mut world = missed_replacement(side);
            world.positions_stale = stale;
            pass_side(&mut world, side);
            assert_eq!(
                world.placed(),
                [(at(side, 58_100.0), size)],
                "stale: {stale}"
            );
        }
    }
}

#[test]
fn an_out_of_date_positions_list_cancels_no_stop_for_a_smaller_one() {
    for side in SIDES {
        let mut world = missed_replacement(side);
        pass_side(&mut world, side);
        assert_eq!(world.placed(), [(at(side, 58_100.0), 1.0)]);
        let new = Order {
            client_order_id: Some("stop".into()),
            side: world.orders[0].side,
            ..sized("stop", 1.0, at(side, 58_100.0))
        };
        let old = (*world.orders[0]).clone();
        world.set_orders(vec![old, new]);
        world.clear();
        world.positions_stale = true;
        look_for_a_minute(&mut world, side);
        assert!(world.sent.is_empty(), "{:?}", world.sent);
        world.positions_stale = false;
        pass_side(&mut world, side);
        assert_eq!(world.cancelled(), ["old"]);
    }
}

#[test]
fn an_out_of_date_positions_list_moves_the_leg_of_a_part_filled_entry_nearer_and_never_farther() {
    for side in SIDES {
        let of = |from: f64, to: f64| {
            let part_filled = Order {
                filled: 0.0005,
                remaining: 0.0005,
                ..entry("e1", Some("tsaslentryaaaaaaaaaaaa"))
            };
            let mut world =
                out_of_date_world(side, vec![part_filled, leg("e1__stop_loss", "e1", from)]);
            world.positions[0] = long(0.0005);
            world.positions[0].position.side = side;
            world.pricing.price.set(at(side, to));
            world
        };
        let moved = |world: &World| {
            let legs = world
                .amends()
                .into_iter()
                .filter(|(id, ..)| id == "e1__stop_loss");
            legs.map(|(_, price, _)| price).collect::<Vec<_>>()
        };
        let mut world = of(57_000.0, 58_000.0);
        pass_side(&mut world, side);
        assert_eq!(moved(&world), [Some(at(side, 58_000.0))]);

        let mut world = of(58_000.0, 56_000.0);
        look_for_a_minute(&mut world, side);
        assert!(moved(&world).is_empty(), "{:?}", world.sent);
        world.positions_stale = false;
        pass_side(&mut world, side);
        assert_eq!(moved(&world), [Some(at(side, 56_000.0))]);
    }
}

// TEAL-1099: no window opens for a position only an out-of-date list shows, so the log says once that it has no stop,
// and once that the list is current again
#[test]
fn a_position_with_no_stop_on_an_out_of_date_list_is_logged_once() {
    for side in SIDES {
        let logged = |world: &World| {
            let events = world.events.iter().filter_map(|event| match event {
                Event::Record(record) => Some(&record.body),
                _ => None,
            });
            let of = |body: &RecordBody| match body {
                RecordBody::Lifecycle { event, .. } => Some(*event),
                _ => None,
            };
            let ours = [
                LifecycleEvent::NoStopOnStaleList,
                LifecycleEvent::PositionsCurrent,
            ];
            let said = events.filter_map(of);
            said.filter(|event| ours.contains(event))
                .collect::<Vec<_>>()
        };
        let mut world = out_of_date_world(side, Vec::new());
        world.venue = Box::new(|_, _| fail("refused"));
        look_for_a_minute(&mut world, side);
        assert_eq!(logged(&world), [LifecycleEvent::NoStopOnStaleList]);
        world.positions_stale = false;
        for _ in 0..2 {
            begin_account_round(&mut world);
        }
        let both = [
            LifecycleEvent::NoStopOnStaleList,
            LifecycleEvent::PositionsCurrent,
        ];
        assert_eq!(logged(&world), both);

        let mut world = out_of_date_world(side, vec![stop("a", 58_000.0)]);
        look_for_a_minute(&mut world, side);
        world.positions_stale = false;
        begin_account_round(&mut world);
        assert!(
            logged(&world).is_empty(),
            "a side with a stop is never named"
        );
    }
}

// a closed side's stop goes on the first current list, and neither moves nor goes before it
#[test]
fn an_out_of_date_positions_list_cancels_no_leftover_until_it_is_current_and_flat() {
    for side in SIDES {
        let mut world = on_side(coinbase(resident(), 1.0, &[("own", 1.0, 58_000.0)]), side);
        pass_side(&mut world, side);
        world.positions_stale = true;
        world.pricing.price.set(at(side, 56_000.0));
        look_for_a_minute(&mut world, side);
        world.positions = Vec::new();
        look_for_a_minute(&mut world, side);
        assert!(wrote(&world).is_empty(), "{:?}", world.sent);
        world.positions_stale = false;
        world.pricing.price.set(at(side, 58_000.0)); // the core prices no flat side
        look_for_a_minute(&mut world, side);
        assert_eq!(world.cancelled()[0], "own");
        assert!(world.placed().is_empty());
    }
}

// where a stop cannot be amended, what the position grew by is covered at once, and nothing is replaced for less
#[test]
fn an_out_of_date_positions_list_covers_a_grown_coinbase_position_and_shrinks_none() {
    for side in SIDES {
        let mut grown = on_side(coinbase(resident(), 1.5, &[("a", 1.0, 58_000.0)]), side);
        grown.positions_stale = true;
        pass_side(&mut grown, side);
        assert_eq!(grown.placed(), [(at(side, 58_000.0), 0.5)]);
        let mut shrunk = on_side(coinbase(resident(), 0.4, &[("a", 1.0, 58_000.0)]), side);
        shrunk.positions_stale = true;
        look_for_a_minute(&mut shrunk, side);
        assert!(wrote(&shrunk).is_empty(), "{:?}", shrunk.sent);
    }
}

/// TEAL-1550: Bybit's engine adds a stop again before it cancels the take profit bound to the old one.
#[test]
fn a_stop_added_again_is_kept_while_the_old_one_leaves() {
    let stop = |id: &str| on("bybit", id, 58_000.0);
    let both = || vec![stop("old"), stop("new")];
    let cancels = |world: &World| {
        let sent = world.sent.iter();
        sent.filter(|a| matches!(a, Action::Cancel { .. })).count()
    };
    let mut world = world_on("bybit", 1.0, both());
    for _ in 0..3 {
        world.pass();
        world.advance(900.0);
    }
    assert_eq!(cancels(&world), 0, "{:?}", world.sent);
    world.set_orders(vec![stop("new")]);
    for _ in 0..20 {
        world.pass();
        world.advance(1_000.0);
    }
    assert!(world.sent.is_empty(), "the new one stays: {:?}", world.sent);
}

/// OKX lists a filled entry's stop as `<algo id>_sl`; the entry's send answered `800` and `900`. Beside it
/// rests the side's one whole stop, `100`.
fn okx_leg_at(price: f64, answer: OrdersRead) -> World {
    let leg = untagged(sized("900_sl", 0.005, price));
    let mut world = world_on("okx", 0.007, vec![sized("100", 0.0, 58_000.0), leg]);
    world.maintainer = MaintainerState::default().reading_before_first_stop();
    world.orders_read = Box::new(move |_| answer);
    let answered = ["800".to_owned(), "900".to_owned()];
    (world.state).remember_own_auto_stop_entries(&answered, ACCOUNT, world.now);
    world
}

fn settle_for_a_minute(world: &mut World) {
    for _ in 0..60 {
        world.pass();
        world.advance(1_000.0);
    }
}

#[test]
fn an_own_sized_stop_nearer_only_from_rounding_goes_after_a_read() {
    for price in [58_000.2, 58_029.0, 57_900.0] {
        let mut world = okx_leg_at(price, OrdersRead::Pending);
        settle(&mut world);
        assert!(world.cancelled().is_empty(), "{price}");
        assert_eq!(reads(&world).len(), 1, "{price}");
        world.orders_read = Box::new(|_| OrdersRead::Covers);
        world.advance(FIRST_STOP_LOOK_MS);
        world.pass();
        assert_eq!(world.cancelled(), vec!["900_sl".to_owned()], "{price}");
    }
}

/// It is moved to the price first, as any own stop, and the list here never shows that move.
#[test]
fn an_own_stop_nearer_by_more_than_rounding_is_not_cancelled_where_it_rests() {
    let mut world = okx_leg_at(58_040.0, OrdersRead::Covers);
    settle_for_a_minute(&mut world);
    assert!(world.cancelled().is_empty());
    let moved = world.amends();
    assert!(
        moved
            .iter()
            .any(|(id, price, _)| id == "900_sl" && *price == Some(58_000.0))
    );
}

#[test]
fn a_nearer_own_stop_stays_where_no_read_can_be_proven() {
    let mut world = okx_leg_at(58_000.2, OrdersRead::Unprovable);
    settle_for_a_minute(&mut world);
    assert!(world.cancelled().is_empty());
    let mut world = okx_leg_at(58_000.2, OrdersRead::Covers);
    world.maintainer = MaintainerState::default();
    settle_for_a_minute(&mut world);
    assert!(world.cancelled().is_empty(), "the host asks for no reads");
}

#[test]
fn the_traders_stop_at_that_price_stays() {
    let mut world = okx_leg_at(58_000.2, OrdersRead::Covers);
    let theirs = untagged(sized("901_sl", 0.005, 58_000.2));
    world.set_orders(vec![sized("100", 0.0, 58_000.0), theirs]);
    settle_for_a_minute(&mut world);
    assert!(world.cancelled().is_empty());
}

/// Such a stop covers its own entry alone. Kept as the side's one stop it would leave a part added without a
/// stop uncovered, and no extra one would ever go.
#[test]
fn okx_places_the_whole_stop_beside_the_entries_own_and_then_clears_them() {
    let first = || untagged(sized("900_sl", 0.005, 58_000.0));
    let nearer = untagged(sized("902_sl", 0.002, 58_000.2));
    for (legs, gone) in [
        (vec![first()], vec!["900_sl"]),
        (vec![first(), nearer], vec!["900_sl", "902_sl"]),
    ] {
        let mut world = okx_leg_at(58_000.0, OrdersRead::Covers);
        let answered = ["801".to_owned(), "902".to_owned()];
        (world.state).remember_own_auto_stop_entries(&answered, ACCOUNT, world.now);
        world.set_orders(legs);
        world.venue = listing_venue();
        settle_for_a_minute(&mut world);
        let Some(Action::PlaceStop { price, amount, .. }) = world.sent.first() else {
            panic!("the whole stop is sent first: {:?}", world.sent);
        };
        assert_eq!((*price, *amount), (58_000.0, 0.0));
        assert_eq!(world.sent.len(), 2, "{:?}", world.sent);
        assert_eq!(world.cancelled(), gone);
    }
}

#[test]
fn okx_keeps_the_entries_own_stop_while_the_whole_one_is_refused() {
    let mut world = okx_leg_at(58_000.0, OrdersRead::Covers);
    world.set_orders(vec![untagged(sized("900_sl", 0.005, 58_000.0))]);
    world.venue = Box::new(|_, _| fail("refused"));
    settle_for_a_minute(&mut world);
    assert!(!world.sent.is_empty());
    assert!(world.cancelled().is_empty());
}
