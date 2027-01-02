//! Ports of `enforcedRiskPlannedStops.test.ts` and `enforcedRiskPlannedStops.gate.test.ts` (the decisions, not
//! the setting's storage or the gate's book), plus TEAL-465 phase 2's rules; each test names the TS test it ports.

use std::collections::BTreeSet;
use std::rc::Rc;

use super::*;
use PlannedStopEffect::*;

const ACCOUNT: &str = "acct";
const SYMBOL: &str = "BTCUSDT";
const PRICE: f64 = 90.0;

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
        decide_hold(Some(false), false, true, PRICE),
        HoldDecision::Hold
    );
    assert_eq!(
        decide_hold(Some(true), false, true, PRICE),
        HoldDecision::Send
    );
    assert_eq!(decide_hold(None, false, true, PRICE), HoldDecision::Send);
}

// TS: "goes to the venue while this device's entry on that side may be filling (its own protective stop)"
#[test]
fn sends_while_this_device_may_be_opening_the_side() {
    assert_eq!(
        decide_hold(Some(false), true, true, PRICE),
        HoldDecision::Send
    );
}

// TS: "refuses a planned stop on the wrong side of the price"
#[test]
fn refuses_a_held_stop_on_the_wrong_side() {
    assert_eq!(
        decide_hold(Some(false), false, false, PRICE),
        HoldDecision::RefuseWrongSide
    );
    // a stop that goes to the venue is the venue's to judge, not the plan's
    assert_eq!(
        decide_hold(Some(true), false, false, PRICE),
        HoldDecision::Send
    );
}

// TS: setPlannedStop throws before anything is held
#[test]
fn refuses_to_hold_a_stop_without_a_positive_price() {
    for price in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, -1.0] {
        let decide = |open, on_side| decide_hold(open, false, on_side, price);
        assert_eq!(decide(Some(false), true), HoldDecision::RefusePrice);
        // the checks before it answer first
        assert_eq!(decide(Some(false), false), HoldDecision::RefuseWrongSide);
        assert_eq!(decide(Some(true), true), HoldDecision::Send);
    }
}

#[test]
fn a_refused_price_changes_nothing() {
    let mut tracker = PlannedStopTracker::new();
    tracker.note_stop_held(short(), PRICE).unwrap();
    tracker.reconcile(&short(), &open_uncovered());
    tracker.note_stop_held(long(), PRICE).unwrap();
    tracker.latch_unconfirmed_stop(short(), "s1");
    for price in [f64::NAN, f64::INFINITY, 0.0, -1.0] {
        for key in [long(), short()] {
            assert_eq!(tracker.note_stop_held(key, price), Err(HeldPriceRefused));
        }
        assert_eq!(tracker.held(&long()), Some(PRICE));
        assert_eq!(tracker.held(&short()), None);
        assert!(tracker.is_latched(&short()));
        assert_eq!(tracker.held_warned_sides(ACCOUNT).len(), 1);
    }
}

// TS: "retires once the venue stops fully cover the open position"
#[test]
fn retires_once_venue_stops_fully_cover_the_open_position() {
    let mut tracker = PlannedStopTracker::new();
    assert_eq!(tracker.reconcile(&long(), &open_covered(false)), vec![]);
    assert_eq!(
        tracker.reconcile(&long(), &open_covered(true)),
        vec![RetirePlannedStop]
    );
}

// TS: "retires when a side seen open is confirmed flat, and never on a flat side it never saw open"
#[test]
fn retires_when_a_side_seen_open_ends_and_never_on_one_never_seen_open() {
    let mut tracker = PlannedStopTracker::new();
    assert_eq!(tracker.reconcile(&long(), &flat()), vec![]);
    assert_eq!(tracker.reconcile(&long(), &open_uncovered()), vec![]);
    assert_eq!(tracker.reconcile(&long(), &flat()), vec![RetirePlannedStop]);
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
    tracker.note_stop_held(long(), 41_000.0).unwrap();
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
    tracker.note_stop_held(long(), 41_000.0).unwrap();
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
    tracker.note_stop_held(long(), 41_000.0).unwrap();
    tracker.note_bracket_confirmed(&long());
    assert_eq!(tracker.reconcile(&long(), &open_uncovered()), vec![]);
}

// TS: "never hands a held stop back to the trader to place"
#[test]
fn never_warns_on_an_auto_stop_loss_side() {
    let mut tracker = PlannedStopTracker::new();
    tracker.note_stop_held(long(), 41_000.0).unwrap();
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
    tracker.note_stop_held(long(), 41_000.0).unwrap();
    assert_eq!(
        tracker.reconcile(&long(), &open_unreadable(false)),
        vec![WarnHeldNotPlaced { held: 41_000.0 }]
    );
}

// Phase 2: an unreadable budget with a reducing stop resting proves nothing, so the held stop waits for a reading.
#[test]
fn waits_with_an_unreadable_budget_while_a_reducing_stop_rests() {
    let mut tracker = PlannedStopTracker::new();
    tracker.note_stop_held(long(), 41_000.0).unwrap();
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
    tracker.note_stop_held(long(), 41_000.0).unwrap();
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
    tracker.note_stop_held(long(), 41_000.0).unwrap();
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
    tracker.note_stop_held(long(), 41_000.0).unwrap();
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
        vec![ReleaseLatch]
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
    tracker.note_stop_held(long(), 41_000.0).unwrap();
    tracker.latch_unconfirmed_stop(short(), "send-1");
    tracker.reconcile(&long(), &open_uncovered());
    tracker.forget();
    assert!(!tracker.is_latched(&short()));
    assert_eq!(tracker.held(&long()), None);
    // the side was forgotten as seen open, so a flat frame is not the trade ending
    assert_eq!(tracker.reconcile(&long(), &flat()), vec![]);
}

/// A tracker whose held-stop warning is up on the long side.
fn warned() -> PlannedStopTracker {
    let mut tracker = PlannedStopTracker::new();
    tracker.note_stop_held(long(), 41_000.0).unwrap();
    assert_eq!(
        tracker.reconcile(&long(), &open_uncovered()),
        vec![WarnHeldNotPlaced { held: 41_000.0 }]
    );
    tracker
}

// TS: "the held-stop warning goes on %s after the setting lost the planned stop elsewhere"
#[test]
fn a_side_with_its_held_warning_up_is_still_visited_until_it_goes() {
    for (clearing, effects) in [
        (open_covered(false), vec![DismissHeldWarning]),
        (flat(), vec![RetirePlannedStop, DismissHeldWarning]),
    ] {
        let mut tracker = warned();
        assert_eq!(
            tracker.held_warned_sides(ACCOUNT),
            vec![(SYMBOL.to_owned(), PlannedStopSide::Long)]
        );
        assert!(tracker.held_warned_sides("other").is_empty());
        assert_eq!(tracker.reconcile(&long(), &open_uncovered()), vec![]);
        assert_eq!(tracker.reconcile(&long(), &clearing), effects);
        assert!(tracker.held_warned_sides(ACCOUNT).is_empty());
        assert!(
            !tracker
                .reconcile(&long(), &clearing)
                .contains(&DismissHeldWarning)
        );
    }
}

// TS: "the held-stop warning goes once a working loss stop shows, though the budget stays unreadable"
#[test]
fn an_unreadable_budget_clears_the_held_warning_on_a_loss_stop_the_orders_show() {
    let mut tracker = warned();
    assert_eq!(tracker.reconcile(&long(), &open_unreadable(true)), vec![]);
    let shown = PlannedStopObservation {
        loss_stop_shown: true,
        ..open_unreadable(true)
    };
    assert_eq!(tracker.reconcile(&long(), &shown), vec![DismissHeldWarning]);
    // a readable budget decides alone
    let mut tracker = warned();
    let uncovered = PlannedStopObservation {
        loss_stop_shown: true,
        ..open_uncovered()
    };
    assert_eq!(tracker.reconcile(&long(), &uncovered), vec![]);
}

// TS: "a stop on an out-of-date order list reopens the side and retires the planned stop; only the warning waits"
#[test]
fn only_the_held_warning_waits_for_a_current_order_list() {
    let mut tracker = warned();
    tracker.latch_unconfirmed_stop(long(), "send-1");
    let stale = PlannedStopObservation {
        cover_known: false,
        ..open_covered(true)
    };
    assert_eq!(
        tracker.reconcile(&long(), &stale),
        vec![RetirePlannedStop, ReleaseLatch]
    );
    assert_eq!(
        tracker.reconcile(&long(), &open_covered(true)),
        vec![RetirePlannedStop, DismissHeldWarning]
    );
}

// TS: "refuses orders no longer once stops cover the position shown, and keeps the planned stop" (TEAL-1099)
#[test]
fn an_unproven_side_releases_a_latch_on_cover_and_ends_nothing_else() {
    let mut tracker = warned();
    tracker.latch_unconfirmed_stop(long(), "send-1");
    let unproven = PlannedStopObservation::default();
    assert_eq!(tracker.reconcile(&long(), &unproven), vec![]);
    let covered = PlannedStopObservation {
        open: None,
        ..open_covered(true)
    };
    assert_eq!(tracker.reconcile(&long(), &covered), vec![ReleaseLatch]);
    assert_eq!(tracker.reconcile(&long(), &covered), vec![]);
    assert_eq!(tracker.held_warned_sides(ACCOUNT).len(), 1);
    // the trade it was seen in still ends on the next proof
    assert_eq!(
        tracker.reconcile(&long(), &flat()),
        vec![RetirePlannedStop, DismissHeldWarning]
    );
}

// TS: "go, with what they remember, when the account is forgotten, another account keeping its own"
#[test]
fn forgetting_an_account_drops_its_held_stops_latches_and_warnings_alone() {
    let mut tracker = warned();
    let other = SideKey::new("other", SYMBOL, PlannedStopSide::Long);
    tracker.latch_unconfirmed_stop(long(), "send-1");
    tracker.latch_unconfirmed_stop(other.clone(), "send-2");
    tracker.note_stop_held(short(), 62_000.0).unwrap();
    assert_eq!(
        tracker.forget_account(ACCOUNT),
        vec![(long(), DismissHeldWarning), (long(), ReleaseLatch)]
    );
    assert!(!tracker.is_latched(&long()));
    assert!(tracker.is_latched(&other));
    assert_eq!(tracker.held(&short()), None);
    assert!(tracker.held_warned_sides(ACCOUNT).is_empty());
    assert_eq!(tracker.forget_account(ACCOUNT), vec![]);
}

mod lists {
    use super::super::super::fixtures::{entry, leg, long as long_row, state, stop};
    use super::*;
    use crate::host::maintainer::{AmountLimits, OrdersRead};
    use crate::host::state::HostPosition;
    use crate::types::{Order, OrderSide, OrderStatus};

    /// Current, complete lists; each test takes one thing away.
    struct Lists {
        positions: Vec<HostPosition>,
        orders: Vec<Order>,
        positions_stale: bool,
        /// TS: `loaded.orders`.
        orders_loaded: Option<bool>,
        orders_stale: bool,
    }

    fn lists(positions: Vec<HostPosition>, orders: Vec<Order>) -> Lists {
        Lists {
            positions,
            orders,
            positions_stale: false,
            orders_loaded: Some(true),
            orders_stale: false,
        }
    }

    impl Lists {
        fn observe(&self, stop_state: Option<StopState>) -> PlannedStopObservation {
            let orders: Vec<_> = self.orders.iter().cloned().map(Rc::new).collect();
            let symbol = &long_row(1.0).position.symbol;
            let view = StoreView {
                exchange_name: "bybit",
                orders: &orders,
                positions: &self.positions,
                positions_loaded: true,
                balance_loaded: true,
                positions_cover: &|_| true,
                positions_requested_at: None,
                positions_undated: 0,
                private_live: true,
                // as the real host builds the two (js/maintainer.rs)
                orders_loaded: self.orders_loaded != Some(false),
                orders_list_read: self.orders_loaded == Some(true),
                orders_stale: self.orders_stale,
                positions_stale: self.positions_stale,
                account_orders_read_at: None,
                orders_read: &|_| OrdersRead::Pending,
                market: None,
                amount_limits: AmountLimits::default(),
                live_book: None,
                remaining_native: &|_| None,
                count_may_be_low: false,
                price_is_old: false,
            };
            let key = SideKey::new(ACCOUNT, symbol, PlannedStopSide::Long);
            PlannedStopObservation::of_lists(&view, &state(), &key, stop_state)
        }
    }

    fn zero_row() -> HostPosition {
        let mut row = long_row(0.0);
        row.position.notional = Some(0.0);
        row
    }

    // TEAL-1099. TS: "while the positions list is out of date"
    #[test]
    fn an_out_of_date_positions_list_proves_a_side_neither_open_nor_flat() {
        for rows in [vec![], vec![zero_row()]] {
            let mut lists = lists(rows, vec![]);
            assert_eq!(lists.observe(None).open, Some(false));
            lists.positions_stale = true;
            assert_eq!(lists.observe(None), PlannedStopObservation::default());
        }
        let mut lists = lists(vec![long_row(1.0)], vec![stop("s1", 90.0)]);
        assert_eq!(lists.observe(None).open, Some(true));
        lists.positions_stale = true;
        let seen = lists.observe(Some(StopState::Fully));
        assert_eq!(seen.open, None);
        assert!(seen.covered, "cover of the position it shows still counts");
        assert!(!seen.reducing_stop_rests && !seen.loss_stop_shown);
    }

    // The chain a host runs: what an out-of-date list does to a planned stop, a latch and the warning.
    #[test]
    fn an_out_of_date_positions_list_ends_no_planned_stop_latch_or_warning() {
        let key = SideKey::new(
            ACCOUNT,
            &long_row(1.0).position.symbol,
            PlannedStopSide::Long,
        );
        for rows in [vec![], vec![zero_row()]] {
            let mut tracker = PlannedStopTracker::new();
            tracker.note_stop_held(key.clone(), 90.0).unwrap();
            let open = lists(vec![long_row(1.0)], vec![]).observe(Some(StopState::None));
            assert_eq!(
                tracker.reconcile(&key, &open),
                vec![WarnHeldNotPlaced { held: 90.0 }]
            );
            tracker.latch_unconfirmed_stop(key.clone(), "gone");
            let mut gap = lists(rows, vec![]);
            gap.positions_stale = true;
            assert_eq!(tracker.reconcile(&key, &gap.observe(None)), vec![]);
            assert!(tracker.is_latched(&key));
            assert_eq!(
                decide_hold(gap.observe(None).open, false, true, PRICE),
                HoldDecision::Send
            );
            gap.positions_stale = false;
            assert_eq!(
                tracker.reconcile(&key, &gap.observe(None)),
                vec![RetirePlannedStop, DismissHeldWarning, ReleaseLatch]
            );
        }
    }

    // TS: "refuses orders no longer once stops cover the position shown, and keeps the planned stop"
    #[test]
    fn cover_of_a_position_an_out_of_date_list_shows_releases_the_latch_alone() {
        let mut gap = lists(vec![long_row(1.0)], vec![stop("s1", 90.0)]);
        gap.positions_stale = true;
        let key = SideKey::new(
            ACCOUNT,
            &long_row(1.0).position.symbol,
            PlannedStopSide::Long,
        );
        let mut tracker = PlannedStopTracker::new();
        tracker.latch_unconfirmed_stop(key.clone(), "gone");
        let uncovered = gap.observe(Some(StopState::Partially));
        assert_eq!(tracker.reconcile(&key, &uncovered), vec![]);
        let covered = gap.observe(Some(StopState::Fully));
        assert_eq!(tracker.reconcile(&key, &covered), vec![ReleaseLatch]);
    }

    #[test]
    fn cover_is_read_from_the_budget_and_known_only_on_a_current_order_list() {
        let mut lists = lists(vec![long_row(1.0)], vec![]);
        for (state, fully, covered) in [
            (StopState::Fully, true, true),
            (StopState::SizedLadder, false, true),
            (StopState::Partially, false, false),
            (StopState::None, false, false),
        ] {
            let seen = lists.observe(Some(state));
            assert_eq!(
                (seen.fully_stopped, seen.covered, seen.cover_known),
                (fully, covered, true),
                "{state:?}"
            );
        }
        assert!(!lists.observe(None).cover_known);
        for (loaded, stale) in [(Some(false), false), (None, false), (Some(true), true)] {
            lists.orders_loaded = loaded;
            lists.orders_stale = stale;
            let seen = lists.observe(Some(StopState::Fully));
            assert!(seen.fully_stopped && seen.covered && !seen.cover_known);
            assert!(seen.reducing_stop_rests, "an unread list may hide a stop");
            assert!(!seen.loss_stop_shown);
        }
    }

    // An order list not known to be read may hide a stop, so with no budget nothing says the held one is missing.
    #[test]
    fn an_order_list_not_known_to_be_read_warns_of_no_missing_stop() {
        let mut lists = lists(vec![long_row(1.0)], vec![]);
        lists.orders_loaded = None;
        let mut tracker = PlannedStopTracker::new();
        tracker.note_stop_held(long(), PRICE).unwrap();
        assert_eq!(tracker.reconcile(&long(), &lists.observe(None)), vec![]);
        assert_eq!(tracker.held(&long()), Some(PRICE));
        lists.orders_loaded = Some(true);
        assert_eq!(
            tracker.reconcile(&long(), &lists.observe(None)),
            vec![WarnHeldNotPlaced { held: PRICE }]
        );
    }

    // A flat side has no position for the budget to cover.
    #[test]
    fn a_side_with_no_position_shown_has_no_cover() {
        let seen = lists(vec![], vec![stop("s1", 90.0)]).observe(Some(StopState::Fully));
        assert_eq!(
            seen,
            PlannedStopObservation {
                open: Some(false),
                ..Default::default()
            }
        );
    }

    // TS: "the held-stop warning stays with an unreadable budget while %s"
    #[test]
    fn a_shown_loss_stop_is_the_positions_and_at_the_venue() {
        let with = |change: fn(&mut Order)| {
            let mut order = stop("s1", 90.0);
            change(&mut order);
            let seen = lists(vec![long_row(1.0)], vec![order]).observe(None);
            (seen.reducing_stop_rests, seen.loss_stop_shown)
        };
        assert_eq!(with(|_| ()), (true, true));
        assert_eq!(with(|o| o.status = OrderStatus::Updating), (true, true));
        assert_eq!(with(|o| o.status = OrderStatus::Creating), (true, false));
        assert_eq!(with(|o| o.status = OrderStatus::Canceling), (false, false));
        assert_eq!(with(|o| o.side = OrderSide::Buy), (false, false));
        let resting = lists(
            vec![long_row(1.0)],
            vec![entry("e1", None), leg("l1", "e1", 90.0)],
        )
        .observe(None);
        assert!(resting.reducing_stop_rests && !resting.loss_stop_shown);
    }
}
