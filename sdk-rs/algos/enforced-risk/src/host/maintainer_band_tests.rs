//! Ports of `enforcedRiskAutoStop.maintainer.test.ts` "auto stop loss past the venue stop band
//! (TEAL-643)": a stop the venue refuses for its distance is re-priced nearer (TEAL-971).

use super::*;
use crate::host::fixtures::*;
use crate::types::PerSide;

const LIMIT: &str = "Order price is not within the price limit";

fn refuse(message: &str) -> SendResult {
    SendResult::Failed {
        message: message.into(),
        may_have_taken_effect: false,
        fields: FailureFields::default(),
    }
}

/// TS `bandedLong`: a long's auto stop against the 60,000 reference, never past the book's band.
fn banded_long(auto_price: f64) -> Box<dyn Fn(&Book) -> AutoStopOrRefused> {
    Box::new(move |book: &Book| {
        let bps = math_min(
            book.auto_stop_max_adverse_move_bps
                .and_then(|bps| bps.long)
                .unwrap_or(7_500.0),
            7_500.0,
        );
        let edge = (60_000.0 * (1.0 - bps / 10_000.0) * 10.0).round() / 10.0;
        AutoStopOrRefused::Price(AutoStopAt {
            price: if auto_price < edge { edge } else { auto_price },
            clamped_by_liquidation: false,
            clamped_by_venue_band: auto_price < edge,
        })
    })
}

/// TS beforeEach: OKX, no stops, a max loss the position cannot lose (the core's 0.1 search floor).
fn okx() -> World {
    let mut world = World::new();
    world.exchange = "okx".into();
    world.set_orders(Vec::new());
    *world.pricing.answer.borrow_mut() = Some(banded_long(0.1));
    world
}

/// A venue that refuses every placement nearer the market than 40,000 for its distance.
fn refuses_below_40k(action: &Action, _: &mut Vec<Rc<Order>>) -> SendResult {
    match action {
        Action::PlaceStop { price, .. } if *price < 40_000.0 => refuse(LIMIT),
        _ => ok_venue(action, &mut Vec::new()),
    }
}

fn band(world: &World) -> Option<f64> {
    world
        .state
        .learned_auto_stop_band(ACCOUNT, SYMBOL, PositionSide::Long)
}

fn sent_prices(world: &World) -> Vec<f64> {
    world.placed().into_iter().map(|(price, _)| price).collect()
}

// TS: "places the stop at the core's band edge, never the 0.1 search floor"
#[test]
fn places_at_the_band_edge() {
    let mut world = okx();
    world.pass();
    assert_eq!(sent_prices(&world), vec![15_000.0]);
    assert_eq!(band(&world), None);
}

// TS: "re-prices inside the band a refusal teaches, in the same pass, never sending a refused price again"
#[test]
fn reprices_inside_the_band_a_refusal_teaches_in_the_same_pass() {
    let mut world = okx();
    world.venue = Box::new(refuses_below_40k);
    world.pass();
    // 75% refused, then half of it, then the 25% floor the venue takes
    assert_eq!(sent_prices(&world), vec![15_000.0, 37_500.0, 45_000.0]);
    assert_eq!(band(&world), Some(2_500.0));
    assert!(world.warnings().is_empty());
    let repriced: Vec<_> = world
        .records()
        .into_iter()
        .filter(|record| record["event"] == "repricedToBand")
        .map(|record| (record["from"].clone(), record["maxAdverseMoveBps"].clone()))
        .collect();
    assert_eq!(
        repriced,
        [
            (15_000.0.into(), 3_750.0.into()),
            (37_500.0.into(), 2_500.0.into())
        ]
    );
}

// TS: "reads a band the refusal names, with or without the refused price (Bybit's share of base)"
#[test]
fn reads_a_band_the_refusal_names() {
    let mut world = okx();
    let mut first = true;
    world.venue = Box::new(move |action, orders| {
        if std::mem::take(&mut first) {
            return refuse("StopLoss(0):150000000 < 30_pcnt of base:600000000");
        }
        ok_venue(action, orders)
    });
    world.pass();
    assert_eq!(sent_prices(&world), vec![15_000.0, 22_200.0]);
}

// TS: "holds a refused price for its backoff once a refusal teaches nothing nearer, then sends it again"
#[test]
fn holds_a_refused_price_for_its_backoff_then_sends_it_again() {
    let mut world = okx();
    world.venue = Box::new(|_, _| refuse(LIMIT));
    world.pass();
    assert_eq!(sent_prices(&world), vec![15_000.0, 37_500.0, 45_000.0]);
    let warned = world.warnings();
    assert_eq!(warned.len(), 1);
    assert!(warned[0].text.contains(LIMIT), "{}", warned[0].text);
    // inside its 10 s backoff the refused 45,000 is not sent again, however often a pass runs
    world.advance(5_000.0);
    world.pass();
    world.pass();
    assert_eq!(world.placed().len(), 3);
    // past it, it is sent again, and its next refusal holds it twice as long
    world.advance(6_000.0);
    world.pass();
    assert_eq!(
        sent_prices(&world),
        vec![15_000.0, 37_500.0, 45_000.0, 45_000.0]
    );
    world.advance(15_000.0);
    world.pass();
    assert_eq!(world.placed().len(), 4);
    world.advance(6_000.0);
    world.pass();
    assert_eq!(world.placed().len(), 5);
}

// TS: "never leaves a side with no stop after one distance refusal of a fixed max-loss price"
#[test]
fn never_leaves_a_side_with_no_stop_after_one_refusal() {
    let mut world = okx();
    *world.pricing.answer.borrow_mut() = Some(banded_long(50_000.0));
    let mut first = true;
    world.venue = Box::new(move |action, orders| {
        if std::mem::take(&mut first) {
            return refuse(LIMIT);
        }
        if let Action::PlaceStop { price, .. } = action {
            *orders = vec![Rc::new(stop("placed", *price))];
            return SendResult::Done {
                ids: vec!["placed".into()],
            };
        }
        ok_venue(action, orders)
    });
    world.pass();
    assert_eq!(sent_prices(&world), vec![50_000.0]);
    assert!(world.warnings()[0].text.contains(LIMIT));
    assert_eq!(band(&world), None);
    for _ in 0..6 {
        world.advance(200_000.0);
        world.pass();
    }
    assert_eq!(sent_prices(&world), vec![50_000.0, 50_000.0]);
}

// TS: "holds a refused amend price for its backoff, which an amend has none of its own"
#[test]
fn holds_a_refused_amend_price_and_arms_its_own_recheck() {
    let mut world = okx();
    world.set_orders(vec![stop("a", 50_000.0)]);
    world.venue = Box::new(|action, orders| match action {
        Action::Amend { .. } => refuse(LIMIT),
        _ => ok_venue(action, orders),
    });
    for _ in 0..6 {
        world.pass();
    }
    let amended = |world: &World| -> Vec<Option<f64>> {
        world
            .amends()
            .into_iter()
            .map(|(_, price, _)| price)
            .collect()
    };
    // a pass inside the 10 s hold sends nothing: the refused 45,000 is sent once
    assert_eq!(
        amended(&world),
        vec![Some(15_000.0), Some(37_500.0), Some(45_000.0)]
    );
    // the hold armed the side's recheck: the host comes back when it ends
    assert_eq!(world.recheck(), Some(10_000.0));
    world.advance(10_100.0);
    world.pass();
    assert_eq!(
        amended(&world),
        vec![
            Some(15_000.0),
            Some(37_500.0),
            Some(45_000.0),
            Some(45_000.0)
        ]
    );
}

// TS: "never blames a refused resize on the price the pass moved the stop to just before"
#[test]
fn never_blames_a_refused_resize_on_the_price_just_moved_to() {
    let mut world = okx();
    world.exchange = "weex".into();
    *world.pricing.answer.borrow_mut() = Some(banded_long(58_000.0));
    let sized = |price: f64| Order {
        amount: 0.5,
        remaining: 0.5,
        ..stop("a", price)
    };
    world.set_orders(vec![sized(57_000.0)]);
    world.venue = Box::new(move |action, orders| match action {
        Action::Amend {
            amount: Some(_), ..
        } => refuse(LIMIT),
        Action::Amend {
            price: Some(price), ..
        } => {
            *orders = vec![Rc::new(sized(*price))];
            SendResult::Done { ids: Vec::new() }
        }
        _ => ok_venue(action, orders),
    });
    world.pass();
    let first = world.amends();
    assert_eq!(first.len(), 2);
    assert_eq!(first[0].1, Some(58_000.0));
    assert!(first[1].2.is_some());
    world.pass();
    assert_eq!(world.amends().len(), 2, "the resize waits (TEAL-1176)");
    world.advance(MOVE_RETRY_MS);
    world.pass();
    // the accepted 58,000 is not held back and teaches no band: the next pass resizes again
    assert_eq!(band(&world), None);
    assert_eq!(world.amends().len(), 3);
    assert!(world.amends()[2].2.is_some());
}

// TS: "forgets the learned band when the side goes flat, so the next trade is priced inside the full band"
#[test]
fn forgets_the_band_when_the_side_goes_flat() {
    let mut world = okx();
    let mut first = true;
    world.venue = Box::new(move |action, orders| {
        if std::mem::take(&mut first) {
            return refuse(LIMIT);
        }
        if let Action::PlaceStop { price, .. } = action {
            *orders = vec![Rc::new(stop("placed", *price))];
        }
        ok_venue(action, orders)
    });
    world.pass();
    assert_eq!(sent_prices(&world), vec![15_000.0, 37_500.0]);
    assert_eq!(band(&world), Some(3_750.0));
    // the trade closes, its stop still showing for a frame
    world.positions = Vec::new();
    world.pass();
    assert_eq!(band(&world), None);
    world.set_orders(Vec::new());
    world.positions = vec![long(1.0)];
    world.advance(60_000.0);
    world.pass();
    assert_eq!(sent_prices(&world), vec![15_000.0, 37_500.0, 15_000.0]);
}

// TS: "backs off as before on a refusal that is not about distance, learning nothing"
#[test]
fn backs_off_as_before_on_a_refusal_not_about_distance() {
    let mut world = okx();
    world.venue = Box::new(|_, _| refuse("Trigger order count exceeds limit"));
    world.pass();
    assert_eq!(sent_prices(&world), vec![15_000.0]);
    assert_eq!(band(&world), None);
}

// TS: "forgets the learned band when auto stop loss stops managing the side"
#[test]
fn forgets_the_band_when_auto_stop_loss_stops_managing_the_side() {
    let mut world = okx();
    let mut first = true;
    world.venue = Box::new(move |action, orders| {
        if std::mem::take(&mut first) {
            return refuse(LIMIT);
        }
        ok_venue(action, orders)
    });
    world.pass();
    assert_eq!(band(&world), Some(3_750.0));
    world.state.mode.auto_stop_loss = false;
    world.pass();
    assert_eq!(band(&world), None);
}

// TS: withFrozenMaxLoss stamps the learned band, so the gate prices inside it too
#[test]
fn the_learned_band_rides_the_book() {
    let mut world = okx();
    world.venue = Box::new(refuses_below_40k);
    world.pass();
    let live = book(&[], crate::settings::MaxLoss::Amount { value: 100.0 });
    let stamped = world
        .state
        .with_frozen_max_loss(&live, saved_on(&CorePricing), false);
    assert_eq!(
        stamped.auto_stop_max_adverse_move_bps,
        Some(PerSide {
            long: Some(2_500.0),
            short: None
        })
    );
}

/// The host's round over the account, which visits no side of a symbol that holds nothing.
fn account_round(world: &mut World) {
    let orders = world.orders.clone();
    world.maintainer.begin_account_round(
        &mut world.state,
        ACCOUNT,
        &world.exchange,
        &orders,
        &world.positions,
        true,
        &|_| world.positions_complete,
        true,
        world.orders_stale,
        world.positions_stale,
        &|_, _| false,
        world.now,
    );
}

/// TEAL-971 (review B of #4489): the stop fills and takes the position along in one frame, so no
/// pass sees the side flat. Lists that prove nothing keep the band.
#[test]
fn a_filled_stop_takes_its_trades_band_along_once_the_lists_prove_it() {
    let open = |world: &mut World| {
        world.positions = vec![long(1.0)];
        world.set_orders(Vec::new());
        world.advance(60_000.0);
        world.pass();
    };
    for (complete, stale, forgets) in [
        (true, false, true),
        (false, false, false),
        (true, true, false),
    ] {
        let mut world = okx();
        world.venue = Box::new(refuses_below_40k);
        world.pass();
        assert_eq!(band(&world), Some(2_500.0));
        account_round(&mut world);
        assert_eq!(band(&world), Some(2_500.0), "the trade is open");

        world.positions = Vec::new();
        world.set_orders(Vec::new());
        world.positions_complete = complete;
        world.orders_stale = stale;
        for _ in 0..3 {
            // past every wait there is: time alone proves nothing
            world.advance(200_000.0);
            account_round(&mut world);
        }
        assert_eq!(band(&world).is_none(), forgets, "{complete} {stale}");
        assert_eq!(world.maintainer.refused_prices.is_empty(), forgets);
        assert_eq!(world.maintainer.last_sent_price.is_empty(), forgets);

        world.positions_complete = true;
        world.orders_stale = false;
        world.sent.clear();
        open(&mut world);
        let first = sent_prices(&world)[0];
        assert_eq!(first, if forgets { 15_000.0 } else { 45_000.0 });
    }
}

/// A venue that refuses every price and names a nearer band each time: the round stops at the cap,
/// and the last refused price waits as any other.
#[test]
fn a_round_reprices_at_most_as_often_as_the_cap() {
    let mut world = okx();
    let mut away = 80;
    world.venue = Box::new(move |_, _| {
        away -= 10;
        refuse(&format!(
            "Order price cannot be more than {away}% away from the reference price"
        ))
    });
    world.pass();
    // the first send and one per band: 90% of 70, 60, 50 and 40; the 30% one is not learned
    let sent = [15_000.0, 22_200.0, 27_600.0, 33_000.0, 38_400.0];
    assert_eq!(sent.len(), 1 + MAX_REPRICES_PER_PASS as usize);
    assert_eq!(sent_prices(&world), sent);
    assert_eq!(band(&world), Some(3_600.0));
    assert_eq!(world.warnings().len(), 1);
    world.advance(5_000.0);
    world.pass();
    assert_eq!(sent_prices(&world), sent, "the last one waits");
    world.advance(6_000.0);
    world.pass();
    assert_eq!(sent_prices(&world)[5], 38_400.0, "then it is sent again");
}

/// TEAL-1002: a host that reads before a first stop used that read up on the refused one, so each
/// re-priced first stop waits on a read of its own, already inside the band.
#[test]
fn a_repriced_first_stop_waits_on_a_new_read() {
    let mut world = okx();
    world.maintainer = MaintainerState::default().reading_before_first_stop();
    world.venue = Box::new(refuses_below_40k);
    let steps: [(&[f64], Option<f64>); 3] = [
        (&[15_000.0], Some(3_750.0)),
        (&[15_000.0, 37_500.0], Some(2_500.0)),
        (&[15_000.0, 37_500.0, 45_000.0], Some(2_500.0)),
    ];
    world.pass();
    for (read, (sent, learned)) in (1..).zip(steps) {
        assert_eq!(sent_prices(&world).len(), sent.len() - 1, "waits on {read}");
        world.orders_read = Box::new(move |asked| match asked == read {
            true => OrdersRead::Covers,
            false => OrdersRead::Pending,
        });
        world.pass();
        assert_eq!(sent_prices(&world), sent);
        assert_eq!(band(&world), learned);
    }
    assert!(world.warnings().is_empty());
}

/// TEAL-971 and TEAL-1176 on one stop: a nearer price the refusal teaches goes out at once, the move
/// refused last waits, whatever its price, and both are forgotten with the trade.
#[test]
fn a_stop_refused_for_its_distance_is_repriced_then_held_until_its_wait_ends() {
    let mut world = okx();
    world.set_orders(vec![stop("a", 50_000.0)]);
    world.venue = Box::new(|action, orders| match action {
        Action::Amend { .. } => refuse(LIMIT),
        _ => ok_venue(action, orders),
    });
    let asked = |world: &World| -> Vec<f64> {
        let amends = world.amends().into_iter();
        amends.filter_map(|(_, price, _)| price).collect()
    };
    world.pass();
    let repriced = [15_000.0, 37_500.0, 45_000.0];
    assert_eq!(asked(&world), repriced, "no hold between them");

    // a price never refused is no refused price, so only the stop's own wait keeps it back
    *world.pricing.answer.borrow_mut() = Some(banded_long(46_000.0));
    world.advance(MOVE_RETRY_MS - 100.0);
    world.pass();
    assert_eq!(asked(&world), repriced, "held");
    world.advance(200.0);
    world.pass();
    assert_eq!(asked(&world)[3..], [46_000.0]);
    assert!(!world.maintainer.move_holds.is_empty());

    world.positions = Vec::new();
    world.set_orders(Vec::new());
    account_round(&mut world);
    assert_eq!(band(&world), None);
    assert!(world.maintainer.move_holds.is_empty());
    *world.pricing.answer.borrow_mut() = Some(banded_long(0.1));
    world.positions = vec![long(1.0)];
    world.set_orders(vec![stop("a", 50_000.0)]);
    world.pass();
    assert_eq!(asked(&world)[4..], repriced, "the next trade starts anew");
}
