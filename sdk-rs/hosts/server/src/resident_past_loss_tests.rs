//! TEAL-1080: what the trader hears, with the app closed too, of a stop that cannot keep the max loss.
use super::*;
use crate::resident_auto_stop::past_loss::RIGHT_AFTER_MS;
use safe_cex_enforced_risk::host::messages::{self, RuntimeMessage};
use tealstreet_events::v1::{
    AUTO_STOP_NO_FIT, AUTO_STOP_NOT_MOVED, AUTO_STOP_PAST_LIQUIDATION, AUTO_STOP_WITHIN_MAX_LOSS,
};

const START: f64 = 1_000_000.0;

/// The notices sent: kind, reason and `stillOpen`.
fn told(world: &World) -> Vec<(&'static str, String, bool)> {
    let risk = world.risk.borrow();
    risk.iter()
        .map(|body| match body {
            AccountBody::RiskAutoStopFailed { t0, .. } => {
                ("failed", t0.reason.clone(), t0.still_open)
            }
            AccountBody::RiskAutoStopResumed { t0 } => {
                ("resumed", t0.reason.clone().unwrap_or_default(), false)
            }
            _ => panic!("no other notice"),
        })
        .collect()
}

fn failed(reason: &str, still_open: bool) -> (&'static str, String, bool) {
    ("failed", reason.to_owned(), still_open)
}

fn over() -> (&'static str, String, bool) {
    ("resumed", AUTO_STOP_WITHIN_MAX_LOSS.to_owned(), false)
}

fn side(world: &World) -> String {
    let k = world.resident.venue_key(SYMBOL, PositionSide::Long);
    format!("{LIFETIME}\0{k}")
}

fn warn(world: &mut World, message: RuntimeMessage) {
    let m = side(world);
    let message = messages::side_message(SYMBOL, PositionSide::Long, message);
    let now = executor::now_ms();
    world.resident.on_event(Event::Warn { m, message }, now);
}

fn clear(world: &mut World) {
    let m = side(world);
    let now = executor::now_ms();
    world.resident.on_event(Event::ClearWarning { m }, now);
}

/// The look a round ends with, at `at`.
fn look(world: &mut World, clock: &ClockGuard, at: f64) {
    clock.set(at);
    let policy = world.resident.policy.take().expect("a delivered policy");
    world.resident.tell_past_loss(&policy.state);
    world.resident.policy = Some(policy);
}

/// A long with a stop, its policy delivered, on `holds`; no round has run.
fn protected_on(holds: Holds) -> World {
    let mut world = world_holding(holds);
    world.venue.store.borrow_mut().orders = vec![full_stop_at("a", 59_000.0)];
    world.resident.deliver(&delivery(1, true));
    world
}

/// The same, seen right for long enough that nothing is inherited.
fn settled(clock: &ClockGuard) -> World {
    let mut world = protected_on(Holds::default());
    look(&mut world, clock, START);
    look(&mut world, clock, START + RIGHT_AFTER_MS);
    assert!(told(&world).is_empty(), "a side that is right says nothing");
    world
}

// The whole way: the maintainer finds no stop within the max loss, and later keeps one.
#[tokio::test]
async fn a_side_no_stop_fits_is_told_once_and_its_end_once() {
    let clock = ClockGuard::at(START);
    let mut control = hyperliquid_world();
    control.resident.deliver(&delivery(1, true));
    control.round(true).await;
    let right = control.placed()[0].trigger_price.unwrap();

    let price = |world: &World, last: f64| {
        let mut store = world.venue.store.borrow_mut();
        let ticker = store.tickers.get_mut(SYMBOL).unwrap();
        (ticker.last, ticker.bid, ticker.ask) = (last, last - 0.1, last + 0.1);
    };
    let mut world = hyperliquid_world();
    price(&world, 58_000.0);
    world.resident.deliver(&delivery(1, true));
    world.round(true).await;
    clock.set(START + 4_000.0);
    world.round(true).await;
    assert!(told(&world).is_empty(), "not for the first seconds");
    for at in [5_000.0, 60_000.0, 600_000.0] {
        clock.set(START + at);
        world.round(true).await;
    }
    assert_eq!(told(&world), [failed(AUTO_STOP_NO_FIT, true)]);

    price(&world, 60_000.0);
    world.venue.store.borrow_mut().orders = vec![device_stop("a", right)];
    for at in [0.0, RIGHT_AFTER_MS, 2.0 * RIGHT_AFTER_MS] {
        clock.set(START + 700_000.0 + at);
        world.round(true).await;
    }
    assert_eq!(told(&world), [failed(AUTO_STOP_NO_FIT, true), over()]);
}

#[tokio::test]
async fn each_case_is_told_once_and_again_only_after_it_was_over() {
    let clock = ClockGuard::at(START);
    for (message, reason, wait) in [
        (messages::auto_no_stop(), AUTO_STOP_NO_FIT, MOVE_DEADLINE_MS),
        (
            messages::auto_past_liquidation(),
            AUTO_STOP_PAST_LIQUIDATION,
            MOVE_DEADLINE_MS,
        ),
        (
            messages::auto_stop_past(SYMBOL, PositionSide::Long, 59_000.0),
            AUTO_STOP_NOT_MOVED,
            0.0,
        ),
    ] {
        clock.set(START);
        let mut world = settled(&clock);
        let mut at = START + 100_000.0;
        for round in 1..=2 {
            clock.set(at);
            warn(&mut world, message.clone());
            if wait > 0.0 {
                look(&mut world, &clock, at + wait - 1.0);
                assert_eq!(told(&world).len(), 2 * (round - 1), "{reason} early");
            }
            for later in [0.0, 1_000.0, 500_000.0] {
                look(&mut world, &clock, at + wait + later);
            }
            assert_eq!(told(&world).len(), 2 * round - 1, "{reason} once");
            at += 600_000.0;
            clock.set(at);
            clear(&mut world);
            look(&mut world, &clock, at);
            look(&mut world, &clock, at + RIGHT_AFTER_MS - 1.0);
            assert_eq!(told(&world).len(), 2 * round - 1, "{reason} not yet right");
            look(&mut world, &clock, at + RIGHT_AFTER_MS);
            look(&mut world, &clock, at + 2.0 * RIGHT_AFTER_MS);
            at += 600_000.0;
        }
        let once = [failed(reason, false), over()];
        assert_eq!(told(&world), [once.clone(), once].concat());
    }
}

// Nothing protects the position meanwhile, so this one waits less.
#[tokio::test]
async fn a_side_without_any_stop_is_told_sooner() {
    let clock = ClockGuard::at(START);
    let mut world = settled(&clock);
    clock.set(START + 100_000.0);
    warn(&mut world, messages::auto_no_stop());
    look(&mut world, &clock, START + 106_000.0);
    assert!(told(&world).is_empty(), "control: a stop rests");
    world.venue.store.borrow_mut().orders.clear();
    look(&mut world, &clock, START + 107_000.0);
    assert_eq!(told(&world), [failed(AUTO_STOP_NO_FIT, false)]);
}

// The mark tells a position from the next one on its side, and is the same wherever it is made.
#[tokio::test]
async fn a_notice_marks_its_position() {
    let clock = ClockGuard::at(START);
    let mark = |change: fn(&mut engine::Position)| {
        clock.set(START);
        let mut world = protected_on(Holds::default());
        change(&mut world.venue.store.borrow_mut().positions[0]);
        warn(&mut world, messages::auto_no_stop());
        look(&mut world, &clock, START + 20_000.0);
        let risk = world.risk.borrow();
        match &risk[..] {
            [AccountBody::RiskAutoStopFailed { t0, .. }] => t0.position.clone().expect("a mark"),
            _ => panic!("one notice"),
        }
    };
    let first = mark(|_| ());
    assert_eq!(first, mark(|_| ()));
    assert_eq!(first.len(), 16);
    assert_ne!(first, mark(|position| position.entry_price += 1.0));
    assert_ne!(first, mark(|position| position.contracts *= 2.0));
}

// The normal seconds a stop takes to follow an add.
#[tokio::test]
async fn a_case_that_ends_at_once_says_nothing() {
    let clock = ClockGuard::at(START);
    let mut world = settled(&clock);
    clock.set(START + 100_000.0);
    warn(&mut world, messages::auto_no_stop());
    look(&mut world, &clock, START + 105_000.0);
    clear(&mut world);
    for at in [106_000.0, 150_000.0, 200_000.0] {
        look(&mut world, &clock, START + at);
    }
    assert!(told(&world).is_empty());
}

// A side whose stop is gone has no warning either for a moment: that is not its end.
#[tokio::test]
async fn a_side_without_a_stop_is_never_told_right() {
    let clock = ClockGuard::at(START);
    let mut world = settled(&clock);
    clock.set(START + 100_000.0);
    warn(&mut world, messages::auto_no_stop());
    look(&mut world, &clock, START + 120_000.0);
    clear(&mut world);
    world.venue.store.borrow_mut().orders.clear();
    for at in [130_000.0, 160_000.0, 300_000.0] {
        look(&mut world, &clock, START + at);
    }
    assert_eq!(told(&world), [failed(AUTO_STOP_NO_FIT, false)]);
}

// A rebuild on this box knows what was told; another box cannot, and says so.
#[tokio::test]
async fn a_successor_repeats_nothing_here_and_marks_it_elsewhere() {
    let clock = ClockGuard::at(START);
    let mut first = settled(&clock);
    clock.set(START + 100_000.0);
    warn(&mut first, messages::auto_no_stop());
    look(&mut first, &clock, START + 120_000.0);
    assert_eq!(told(&first), [failed(AUTO_STOP_NO_FIT, false)]);
    let holds = first.resident.unresolved.clone();
    drop(first);

    for (holds, heard) in [
        (holds, vec![]),
        (Holds::default(), vec![failed(AUTO_STOP_NO_FIT, true)]),
    ] {
        clock.set(START + 200_000.0);
        let mut next = protected_on(holds);
        warn(&mut next, messages::auto_no_stop());
        for at in [200_000.0, 220_000.0, 400_000.0] {
            look(&mut next, &clock, START + at);
        }
        assert_eq!(told(&next), heard);
        clear(&mut next);
        for at in [500_000.0, 530_000.0, 560_000.0] {
            look(&mut next, &clock, START + at);
        }
        assert_eq!(told(&next), [heard, vec![over()]].concat());
    }
}

// Closed, or Auto SL off: nothing is right again, so nothing says it is.
#[tokio::test]
async fn a_closed_side_or_auto_sl_off_ends_it_without_a_word() {
    let clock = ClockGuard::at(START);
    for closed in [true, false] {
        clock.set(START);
        let mut world = settled(&clock);
        clock.set(START + 100_000.0);
        warn(&mut world, messages::auto_no_stop());
        look(&mut world, &clock, START + 120_000.0);
        clear(&mut world);
        if closed {
            let row = world.venue.store.borrow_mut().positions.remove(0);
            look(&mut world, &clock, START + 130_000.0);
            world.venue.store.borrow_mut().positions.push(row);
        } else {
            world.resident.deliver(&delivery(2, false));
            world.resident.deliver(&delivery(3, true));
        }
        for at in [140_000.0, 170_000.0, 300_000.0] {
            look(&mut world, &clock, START + at);
        }
        let heard = [failed(AUTO_STOP_NO_FIT, false)];
        assert_eq!(told(&world), heard, "closed: {closed}");
    }
}

// Where a page writes the stops, it warns by itself.
#[tokio::test]
async fn nothing_is_told_while_a_page_writes() {
    let clock = ClockGuard::at(START);
    let mut world = settled(&clock);
    world.held.set(true);
    clock.set(START + 100_000.0);
    warn(&mut world, messages::auto_no_stop());
    look(&mut world, &clock, START + 120_000.0);
    assert!(told(&world).is_empty());
    world.held.set(false);
    look(&mut world, &clock, START + 130_000.0);
    assert_eq!(told(&world), [failed(AUTO_STOP_NO_FIT, false)], "control");
}
