//! Ports of `enforcedRiskPlannedStops.test.ts` and `enforcedRiskPlannedStops.gate.test.ts` (the decisions, not
//! the setting's storage or the gate's book), plus TEAL-465 phase 2's rules; each test names the TS test it ports.

use std::collections::BTreeSet;

use super::*;
use PlannedStopEffect::*;

const ACCOUNT: &str = "acct";
const SYMBOL: &str = "BTCUSDT";

fn long() -> SideKey {
    SideKey::new(ACCOUNT, SYMBOL, PlannedStopSide::Long)
}

fn short() -> SideKey {
    SideKey::new(ACCOUNT, SYMBOL, PlannedStopSide::Short)
}

fn flat() -> PlannedStopObservation {
    PlannedStopObservation {
        open: Some(false),
        ..Default::default()
    }
}

fn open_uncovered() -> PlannedStopObservation {
    PlannedStopObservation {
        open: Some(true),
        cover_known: true,
        ..Default::default()
    }
}

fn open_covered(fully: bool) -> PlannedStopObservation {
    PlannedStopObservation {
        open: Some(true),
        cover_known: true,
        covered: true,
        fully_stopped: fully,
        reducing_stop_rests: true,
        ..Default::default()
    }
}

fn open_unreadable(reducing_stop_rests: bool) -> PlannedStopObservation {
    PlannedStopObservation {
        open: Some(true),
        reducing_stop_rests,
        ..Default::default()
    }
}

// TS: "goes to the venue when the side is open, or not proven flat"
#[test]
fn holds_only_on_a_side_proven_flat() {
    assert_eq!(
        decide_hold("bybit", Some(false), false, true),
        HoldDecision::Hold
    );
    assert_eq!(
        decide_hold("bybit", Some(true), false, true),
        HoldDecision::Send
    );
    assert_eq!(decide_hold("bybit", None, false, true), HoldDecision::Send);
}

// TS: "goes to the venue while this device's entry on that side may be filling (its own protective stop)"
#[test]
fn sends_while_this_device_may_be_opening_the_side() {
    assert_eq!(
        decide_hold("bybit", Some(false), true, true),
        HoldDecision::Send
    );
}

// TS: "refuses a planned stop on the wrong side of the price"
#[test]
fn refuses_a_held_stop_on_the_wrong_side() {
    assert_eq!(
        decide_hold("bybit", Some(false), false, false),
        HoldDecision::RefuseWrongSide
    );
    // a stop that goes to the venue is the venue's to judge, not the plan's
    assert_eq!(
        decide_hold("bybit", Some(true), false, false),
        HoldDecision::Send
    );
}

// Phase 2: `holdStopAsPlanned` asks `placesRealStopWhileFlat`. No venue has met the bar, so every venue holds.
#[test]
fn every_venue_holds_while_none_keeps_a_real_stop_while_flat() {
    for venue in [
        "bybit",
        "bybitinverse",
        "hyperliquid",
        "bitunix",
        "blofin",
        "kucoin",
        "mexc",
        "lighter",
        "bitget",
        "not-a-venue",
    ] {
        assert!(!places_real_stop_while_flat(venue), "{venue}");
        assert_eq!(
            decide_hold(venue, Some(false), false, true),
            HoldDecision::Hold,
            "{venue}"
        );
    }
}

// TS: "retires once the venue stops fully cover the open position"
#[test]
fn retires_once_venue_stops_fully_cover_the_open_position() {
    let mut tracker = PlannedStopTracker::new();
    assert_eq!(
        tracker.reconcile(&long(), &open_covered(false)),
        vec![DismissHeldWarning]
    );
    assert_eq!(
        tracker.reconcile(&long(), &open_covered(true)),
        vec![RetirePlannedStop, DismissHeldWarning]
    );
}

// TS: "retires when a side seen open is confirmed flat, and never on a flat side it never saw open"
#[test]
fn retires_when_a_side_seen_open_ends_and_never_on_one_never_seen_open() {
    let mut tracker = PlannedStopTracker::new();
    assert_eq!(tracker.reconcile(&long(), &flat()), vec![]);
    assert_eq!(tracker.reconcile(&long(), &open_uncovered()), vec![]);
    assert_eq!(
        tracker.reconcile(&long(), &flat()),
        vec![RetirePlannedStop, DismissHeldWarning]
    );
    // the trade's end is seen once
    assert_eq!(tracker.reconcile(&long(), &flat()), vec![]);
}

// TS: "leaves the other side alone"
#[test]
fn leaves_the_other_side_alone() {
    let mut tracker = PlannedStopTracker::new();
    tracker.reconcile(&long(), &open_uncovered());
    assert_eq!(tracker.reconcile(&short(), &flat()), vec![]);
    assert_eq!(
        tracker.reconcile(&long(), &PlannedStopObservation::default()),
        vec![]
    );
}

// TS: "says so, persistently, when a frame then shows the held side open with no venue stop"
#[test]
fn warns_once_when_the_held_side_shows_open_with_no_venue_cover() {
    let mut tracker = PlannedStopTracker::new();
    tracker.note_stop_held(long(), 41_000.0);
    assert_eq!(
        tracker.reconcile(&long(), &open_uncovered()),
        vec![WarnHeldNotPlaced { held: 41_000.0 }]
    );
    assert_eq!(tracker.reconcile(&long(), &open_uncovered()), vec![]);
}

// TS: "does not warn about a held stop while its entry is still attaching it, even if the frame comes first"
#[test]
fn does_not_warn_while_an_opening_send_may_still_attach_it() {
    let mut tracker = PlannedStopTracker::new();
    tracker.note_stop_held(long(), 41_000.0);
    let sending = PlannedStopObservation {
        sending: true,
        ..open_uncovered()
    };
    assert_eq!(tracker.reconcile(&long(), &sending), vec![]);
    assert_eq!(tracker.held(&long()), Some(41_000.0));
}

// TS: "does not warn about a held stop once an entry carried it to the venue"
#[test]
fn does_not_warn_once_an_entry_carried_it() {
    let mut tracker = PlannedStopTracker::new();
    tracker.note_stop_held(long(), 41_000.0);
    tracker.note_bracket_confirmed(&long());
    assert_eq!(tracker.reconcile(&long(), &open_uncovered()), vec![]);
}

// TS: "never hands a held stop back to the trader to place"
#[test]
fn never_warns_on_an_auto_stop_loss_side() {
    let mut tracker = PlannedStopTracker::new();
    tracker.note_stop_held(long(), 41_000.0);
    let auto = PlannedStopObservation {
        auto_stop: true,
        ..open_uncovered()
    };
    assert_eq!(tracker.reconcile(&long(), &auto), vec![]);
    assert_eq!(tracker.held(&long()), None);
}

// Phase 2: an unreadable budget still warns when no reducing stop rests on the side.
#[test]
fn warns_with_an_unreadable_budget_when_no_reducing_stop_rests() {
    let mut tracker = PlannedStopTracker::new();
    tracker.note_stop_held(long(), 41_000.0);
    assert_eq!(
        tracker.reconcile(&long(), &open_unreadable(false)),
        vec![WarnHeldNotPlaced { held: 41_000.0 }]
    );
}

// Phase 2: an unreadable budget with a reducing stop resting proves nothing, so the held stop waits for a reading.
#[test]
fn waits_with_an_unreadable_budget_while_a_reducing_stop_rests() {
    let mut tracker = PlannedStopTracker::new();
    tracker.note_stop_held(long(), 41_000.0);
    assert_eq!(tracker.reconcile(&long(), &open_unreadable(true)), vec![]);
    assert_eq!(tracker.held(&long()), Some(41_000.0));
    assert_eq!(
        tracker.reconcile(&long(), &open_uncovered()),
        vec![WarnHeldNotPlaced { held: 41_000.0 }]
    );
}

// Phase 2: the held-stop warning goes when the trade ends.
#[test]
fn dismisses_the_held_warning_when_the_trade_ends() {
    let mut tracker = PlannedStopTracker::new();
    tracker.note_stop_held(long(), 41_000.0);
    tracker.reconcile(&long(), &open_uncovered());
    assert_eq!(
        tracker.reconcile(&long(), &flat()),
        vec![RetirePlannedStop, DismissHeldWarning]
    );
}

// Phase 2: the held-stop warning goes when the planned stop is removed.
#[test]
fn dismisses_the_held_warning_when_the_planned_stop_is_removed() {
    let mut tracker = PlannedStopTracker::new();
    tracker.note_stop_held(long(), 41_000.0);
    assert_eq!(
        tracker.planned_stop_cleared(&long()),
        vec![DismissHeldWarning]
    );
    assert_eq!(tracker.held(&long()), None);
    assert_eq!(tracker.reconcile(&long(), &open_uncovered()), vec![]);
}

// TS: "closes the side until a venue stop covers the position"
#[test]
fn a_latch_closes_the_side_until_a_venue_stop_covers_the_position() {
    let mut tracker = PlannedStopTracker::new();
    tracker.note_stop_held(long(), 41_000.0);
    tracker.latch_unconfirmed_stop(long(), "send-1");
    assert!(tracker.is_latched(&long()));
    // latching hands the held stop to the latch's own warning
    assert_eq!(tracker.held(&long()), None);
    assert_eq!(
        tracker.latched_sides(ACCOUNT),
        vec![(SYMBOL.to_owned(), PlannedStopSide::Long)]
    );
    assert!(tracker.latched_sides("other").is_empty());
    assert_eq!(tracker.reconcile(&long(), &open_uncovered()), vec![]);
    assert!(tracker.is_latched(&long()));
    assert_eq!(
        tracker.reconcile(&long(), &open_covered(false)),
        vec![DismissHeldWarning, ReleaseLatch]
    );
    assert!(!tracker.is_latched(&long()));
}

// TS: "stays closed while flat if the ledger still holds the send, and opens once it does not"
#[test]
fn a_latch_stays_while_flat_with_its_send_held_and_opens_once_it_is_not() {
    let mut tracker = PlannedStopTracker::new();
    tracker.latch_unconfirmed_stop(long(), "send-1");
    let holding = PlannedStopObservation {
        held_sends: BTreeSet::from(["send-1".to_owned()]),
        ..flat()
    };
    assert_eq!(tracker.reconcile(&long(), &holding), vec![]);
    assert!(tracker.is_latched(&long()));
    assert_eq!(tracker.reconcile(&long(), &flat()), vec![ReleaseLatch]);
    // an unproven frame never releases
    tracker.latch_unconfirmed_stop(long(), "send-2");
    assert_eq!(
        tracker.reconcile(&long(), &PlannedStopObservation::default()),
        vec![]
    );
    assert!(tracker.is_latched(&long()));
}

#[test]
fn forget_drops_every_page_memory() {
    let mut tracker = PlannedStopTracker::new();
    tracker.note_stop_held(long(), 41_000.0);
    tracker.latch_unconfirmed_stop(short(), "send-1");
    tracker.reconcile(&long(), &open_uncovered());
    tracker.forget();
    assert!(!tracker.is_latched(&short()));
    assert_eq!(tracker.held(&long()), None);
    // the side was forgotten as seen open, so a flat frame is not the trade ending
    assert_eq!(tracker.reconcile(&long(), &flat()), vec![]);
}
