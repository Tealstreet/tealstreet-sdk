//! Ports of `enforcedRiskAutoStop.test.ts` (state) and the ownership rules the maintainer tests
//! pin; each test names the TS test it ports.

use std::rc::Rc;

use serde_json::json;

use super::*;
use crate::host::fixtures::*;
use crate::host::maintainer::CorePricing;
use crate::settings::{AccountOverride, MaxLoss};
use crate::types::{BracketEntry, Literal, OrderExtra};

fn percent(value: f64) -> MaxLoss {
    MaxLoss::PercentOfAdjustedBalance { value }
}

fn rcs(orders: Vec<Order>) -> Vec<Rc<Order>> {
    orders.into_iter().map(Rc::new).collect()
}

// TS: "runs only with the mode on, the switch on, a perp and a venue that can keep it"
#[test]
fn runs_only_with_the_mode_and_switch_on_a_perp_and_a_venue() {
    let mut state = state();
    let market = market();
    state.mode.enabled = false;
    assert!(!state.auto_stop_active(ACCOUNT, Some(&market), "bybit"));
    state.mode.enabled = true;
    state.mode.auto_stop_loss = false;
    assert!(!state.auto_stop_active(ACCOUNT, Some(&market), "bybit"));
    state.mode.auto_stop_loss = true;
    assert!(state.auto_stop_active(ACCOUNT, Some(&market), "bybit"));
    let spot = Market {
        is_spot: Some(true),
        ..market.clone()
    };
    assert!(!state.auto_stop_active(ACCOUNT, Some(&spot), "bybit"));
    assert!(!state.auto_stop_active(ACCOUNT, Some(&market), "binance"));
    assert!(!state.auto_stop_active(ACCOUNT, None, "bybit"));
    // TS: "uses the maintainer predicate for supported, unsupported, exempt and disabled accounts"
    state.mode.account_overrides.insert(
        ACCOUNT.into(),
        AccountOverride::Exempt {
            exempt: Literal,
            max_loss_by_kind: None,
        },
    );
    assert!(!state.auto_stop_active(ACCOUNT, Some(&market), "bybit"));
}

// TS: "names an unavailable venue and stays quiet where it runs"
#[test]
fn names_an_unavailable_venue() {
    assert!(
        auto_stop_unavailable("binanceinverse", Some("Binance Inverse"))
            .unwrap()
            .starts_with("Auto stop loss isn't available on Binance Inverse yet: ")
    );
    assert_eq!(auto_stop_unavailable("bybit", Some("Bybit")), None);
}

// TS: "owns only tagged stops: an untagged stop is the trader's (TEAL-645)"
#[test]
fn owns_only_tagged_stops() {
    let state = state();
    let sl = stop("stop", 59_000.0);
    let tp = Order {
        id: "tp".into(),
        order_type: crate::types::OrderType::TakeProfit,
        price: 61_000.0,
        ..sl.clone()
    };
    let entry = entry("entry", None);
    assert!(is_loss_stop_for(&sl, SYMBOL, PositionSide::Long));
    assert!(!is_loss_stop_for(&sl, SYMBOL, PositionSide::Short));
    assert!(!is_loss_stop_for(&tp, SYMBOL, PositionSide::Long));
    assert!(!is_loss_stop_for(&entry, SYMBOL, PositionSide::Long));
    let manual = Order {
        id: "manual".into(),
        ..untagged(sl.clone())
    };
    let whole = |orders: Vec<Order>| {
        let orders = rcs(orders);
        state
            .whole_stop_of(ACCOUNT, &orders, &orders, SYMBOL, PositionSide::Long, T0)
            .map(|o| o.id.clone())
    };
    assert_eq!(whole(vec![manual]), None);
    assert_eq!(whole(vec![entry, tp, sl.clone()]), Some("stop".into()));
    let attached = Order {
        parent_id: Some("entry".into()),
        ..sl
    };
    assert_eq!(whole(vec![attached.clone()]), None);
    // a venue that names a group as the parent marks the stop (Orderly, TEAL-936)
    let marked = Order {
        extra: Some(OrderExtra {
            stop_scope: Some(crate::types::OrderStopScope::Standalone),
            conditional_order_price: None,
            filled_in_placement_units: None,
        }),
        ..attached
    };
    assert_eq!(whole(vec![marked]), Some("stop".into()));
}

/// TEAL-936: ownership of a marked stop comes from its own history, not from a missing entry.
#[test]
fn a_marked_stop_is_not_read_as_an_entrys_leg() {
    let marked = |scope| Order {
        parent_id: Some("group".into()),
        extra: Some(OrderExtra {
            stop_scope: scope,
            conditional_order_price: None,
            filled_in_placement_units: None,
        }),
        ..untagged(stop("stop", 59_000.0))
    };
    assert!(marked(None).is_attached());
    assert!(marked(Some(crate::types::OrderStopScope::Position)).is_attached());
    assert!(!marked(Some(crate::types::OrderStopScope::Standalone)).is_attached());
    assert!(!untagged(stop("stop", 59_000.0)).is_attached());
}

// TS: "keeps the same Full stop on every device: the position slot, then the lowest venue id"
#[test]
fn keeps_the_same_whole_stop_on_every_device() {
    let state = state();
    let numbered = |id: &str| stop(id, 58_000.0);
    let whole = |orders: Vec<Order>| {
        let orders = rcs(orders);
        state
            .whole_stop_of(ACCOUNT, &orders, &orders, SYMBOL, PositionSide::Long, T0)
            .map(|o| o.id.clone())
    };
    // numeric ids by value, else by text
    assert_eq!(
        whole(vec![numbered("100"), numbered("99")]),
        Some("99".into())
    );
    assert_eq!(whole(vec![numbered("b"), numbered("a")]), Some("a".into()));
    let slot = Order {
        extra: Some(OrderExtra {
            stop_scope: Some(crate::types::OrderStopScope::Position),
            conditional_order_price: None,
            filled_in_placement_units: None,
        }),
        ..numbered("z")
    };
    assert_eq!(whole(vec![numbered("a"), slot]), Some("z".into()));
}

// TS: "labels a stop as auto only while auto stop loss runs there"
#[test]
fn labels_a_stop_as_auto_only_while_it_runs() {
    let mut state = state();
    let market = market();
    let order = stop("stop", 59_000.0);
    state.mode.auto_stop_loss = false;
    assert!(!state.is_auto_stop_order(&order, ACCOUNT, Some(&market), Some("bybit"), &[], T0));
    state.mode.auto_stop_loss = true;
    assert!(state.is_auto_stop_order(&order, ACCOUNT, Some(&market), Some("bybit"), &[], T0));
    assert!(!state.is_auto_stop_order(
        &untagged(order.clone()),
        ACCOUNT,
        Some(&market),
        Some("bybit"),
        &[],
        T0
    ));
    assert!(!state.is_auto_stop_order(&order, ACCOUNT, Some(&market), None, &[], T0));
    // TS: "labels its stops as the trader's, and lets the trader move them" (an excluded side)
    state.set_auto_stop_exclusions(&[SideRef {
        account: ACCOUNT.into(),
        symbol: SYMBOL.into(),
        side: PositionSide::Long,
    }]);
    assert!(!state.is_auto_stop_order(&order, ACCOUNT, Some(&market), Some("bybit"), &[], T0));
}

// TS: "freezes when the trade opens, keeps it while open, and forgets it when flat", but forgetting it is only
// `closed_trade.rs`'s to do here (TEAL-1071)
#[test]
fn freezes_on_open_and_keeps_it_through_every_other_state() {
    let mut state = state();
    let max_loss = percent(1.0);
    let note = |state: &mut AutoStopState, trade, resolved| {
        state.note_auto_stop_trade(
            ACCOUNT,
            SYMBOL,
            PositionSide::Long,
            Some(trade),
            &max_loss,
            Some(resolved),
            false,
            "USD",
        )
    };
    note(&mut state, AutoStopTradeState::Open, 100.0);
    assert_eq!(
        state
            .frozen_max_loss_of(ACCOUNT, SYMBOL, &max_loss, false, None)
            .long,
        Some(100.0)
    );
    note(&mut state, AutoStopTradeState::Open, 140.0);
    assert_eq!(
        state
            .frozen_max_loss_of(ACCOUNT, SYMBOL, &max_loss, false, None)
            .long,
        Some(100.0)
    );
    for trade in [
        AutoStopTradeState::Flat,
        AutoStopTradeState::IdleUnproven,
        AutoStopTradeState::Resting,
        AutoStopTradeState::RestingUnproven,
    ] {
        note(&mut state, trade, 140.0);
        assert_eq!(
            state
                .frozen_max_loss_of(ACCOUNT, SYMBOL, &max_loss, false, None)
                .long,
            Some(100.0),
            "{trade:?}"
        );
    }
    state.forget_open_frozen_max_loss(ACCOUNT, SYMBOL, PositionSide::Long);
    assert_eq!(state.frozen(), &json!({}));
    note(&mut state, AutoStopTradeState::Resting, 140.0);
    note(&mut state, AutoStopTradeState::Flat, 140.0);
    assert_eq!(
        state.frozen(),
        &json!({}),
        "a resting record goes when flat"
    );
}

// TS: "re-freezes when the max loss setting changes"
#[test]
fn refreezes_when_the_setting_changes() {
    let mut state = state();
    state.note_auto_stop_trade(
        ACCOUNT,
        SYMBOL,
        PositionSide::Long,
        Some(AutoStopTradeState::Open),
        &percent(1.0),
        Some(100.0),
        false,
        "USD",
    );
    let raised = percent(2.0);
    assert_eq!(
        state
            .frozen_max_loss_of(ACCOUNT, SYMBOL, &raised, false, None)
            .long,
        None
    );
    state.note_auto_stop_trade(
        ACCOUNT,
        SYMBOL,
        PositionSide::Long,
        Some(AutoStopTradeState::Open),
        &raised,
        Some(200.0),
        false,
        "USD",
    );
    assert_eq!(
        state
            .frozen_max_loss_of(ACCOUNT, SYMBOL, &raised, false, None)
            .long,
        Some(200.0)
    );
}

// TS: "applies to the book only while auto stop loss is on"
#[test]
fn applies_the_frozen_max_loss_only_while_auto_stop_loss_is_on() {
    let mut state = state();
    let max_loss = percent(1.0);
    state.note_auto_stop_trade(
        ACCOUNT,
        SYMBOL,
        PositionSide::Long,
        Some(AutoStopTradeState::Open),
        &max_loss,
        Some(100.0),
        false,
        "USD",
    );
    let mut live = book(&[], max_loss);
    live.positions = vec![long(0.1).position];
    state.mode.auto_stop_loss = false;
    assert_eq!(
        state
            .with_frozen_max_loss(&live, saved_on(&CorePricing), false)
            .frozen_max_loss,
        None
    );
    state.mode.auto_stop_loss = true;
    let frozen = state
        .with_frozen_max_loss(&live, saved_on(&CorePricing), false)
        .frozen_max_loss;
    assert_eq!(
        frozen,
        Some(crate::types::PerSide {
            long: Some(100.0),
            short: None
        })
    );
}

// TS (flatSide): "never amends the entry stop because the balance moved" / "prices the position at its fill
// from the current max loss": a resting record counts only for the entry stops, and is replaced at the fill
#[test]
fn a_resting_record_prices_only_entry_stops_and_is_replaced_at_the_fill() {
    let mut state = state();
    let max_loss = percent(1.0);
    let note = |state: &mut AutoStopState, trade, resolved, renew| {
        state.note_auto_stop_trade(
            ACCOUNT,
            SYMBOL,
            PositionSide::Long,
            Some(trade),
            &max_loss,
            resolved,
            renew,
            "USD",
        )
    };
    note(&mut state, AutoStopTradeState::Resting, Some(100.0), false);
    assert_eq!(
        state
            .frozen_max_loss_of(ACCOUNT, SYMBOL, &max_loss, true, None)
            .long,
        Some(100.0)
    );
    assert_eq!(
        state
            .frozen_max_loss_of(ACCOUNT, SYMBOL, &max_loss, false, None)
            .long,
        None
    );
    note(&mut state, AutoStopTradeState::Resting, Some(120.0), false);
    assert_eq!(
        state
            .frozen_max_loss_of(ACCOUNT, SYMBOL, &max_loss, true, None)
            .long,
        Some(100.0)
    );
    // TS: "prices a new entry on that side from the current max loss" (renew)
    note(&mut state, AutoStopTradeState::Resting, Some(130.0), true);
    assert_eq!(
        state
            .frozen_max_loss_of(ACCOUNT, SYMBOL, &max_loss, true, None)
            .long,
        Some(130.0)
    );
    note(&mut state, AutoStopTradeState::Open, Some(150.0), false);
    assert_eq!(
        state
            .frozen_max_loss_of(ACCOUNT, SYMBOL, &max_loss, false, None)
            .long,
        Some(150.0)
    );
    // TS: "keeps an open trade's record while positions are not loaded yet"
    state.note_auto_stop_trade(
        ACCOUNT,
        SYMBOL,
        PositionSide::Long,
        None,
        &max_loss,
        Some(1.0),
        false,
        "USD",
    );
    assert_eq!(
        state
            .frozen_max_loss_of(ACCOUNT, SYMBOL, &max_loss, false, None)
            .long,
        Some(150.0)
    );
}

// TS (TEAL-633, TEAL-1071): only resting records outside the live set go, and `keeps` holds an opening's side
#[test]
fn forgets_only_resting_records_outside_the_live_set() {
    let max_loss = percent(1.0);
    for (live, keeps_short, short) in [
        (false, false, None),
        (false, true, Some(60.0)),
        (true, false, Some(60.0)),
    ] {
        let mut state = state();
        for (side, trade, value) in [
            (PositionSide::Long, AutoStopTradeState::Open, 100.0),
            (PositionSide::Short, AutoStopTradeState::Resting, 60.0),
        ] {
            state.note_auto_stop_trade(
                ACCOUNT,
                SYMBOL,
                side,
                Some(trade),
                &max_loss,
                Some(value),
                false,
                "USD",
            );
        }
        let live = live.then(|| SYMBOL.to_owned()).into_iter().collect();
        state.forget_frozen_max_loss_beyond(ACCOUNT, &live, &|_, side| {
            keeps_short && side == PositionSide::Short
        });
        let left = state.frozen_max_loss_of(ACCOUNT, SYMBOL, &max_loss, true, None);
        assert_eq!((left.long, left.short), (Some(100.0), short));
    }
}

// TS: "hands the slot to the trader by id, and only on the trader's account"
#[test]
fn hands_the_slot_to_the_trader_by_id_on_their_account_only() {
    let mut state = state();
    state.set_stored_owned(&json!({ "ids": { ACCOUNT: { "full": 1 } }, "fresh": true }));
    let full_stop = Order {
        extra: Some(OrderExtra {
            stop_scope: Some(crate::types::OrderStopScope::Position),
            conditional_order_price: None,
            filled_in_placement_units: None,
        }),
        ..untagged(stop("full", 59_000.0))
    };
    let whole = |state: &AutoStopState| {
        let orders = rcs(vec![full_stop.clone()]);
        state
            .whole_stop_of(ACCOUNT, &orders, &orders, SYMBOL, PositionSide::Long, T0)
            .map(|o| o.id.clone())
    };
    assert_eq!(whole(&state), Some("full".into()));
    let elsewhere = Order {
        id: "elsewhere".into(),
        ..full_stop.clone()
    };
    state.note_trader_full_stop(
        "other",
        &rcs(vec![elsewhere]),
        SYMBOL,
        PositionSide::Long,
        "bybit",
        T0,
    );
    state.note_trader_full_stop(
        "other",
        &rcs(vec![full_stop.clone()]),
        SYMBOL,
        PositionSide::Long,
        "bybit",
        T0,
    );
    assert_eq!(whole(&state), Some("full".into()));
    let handed = state.note_trader_full_stop(
        ACCOUNT,
        &rcs(vec![full_stop.clone()]),
        SYMBOL,
        PositionSide::Long,
        "bybit",
        T0,
    );
    assert_eq!(handed, vec!["full".to_owned()]);
    assert_eq!(whole(&state), None);
    // TS: "gives the slot to the trader ... and back on its own placement": a later own record wins again
    state.remember_own_auto_stop("full", ACCOUNT, T0);
    assert_eq!(whole(&state), Some("full".into()));
}

// TS: "sends every change of the record to the server as it is made"
#[test]
fn sends_every_record_change() {
    let mut state = state();
    state.remember_own_auto_stop("placed", ACCOUNT, T0);
    let changes = state.take_owned_changes();
    assert_eq!(changes.len(), 1);
    assert_eq!(
        changes[0].to_json(),
        json!({ "ids": { ACCOUNT: { "placed": T0 } } })
    );
    // an id already recorded at that time or later writes nothing
    state.remember_own_auto_stop("placed", ACCOUNT, T0);
    assert!(state.take_owned_changes().is_empty());
}

// TS: "keeps its long-lived stop recorded while newer placements fill the record"
#[test]
fn keeps_its_long_lived_stop_recorded() {
    let mut state = state();
    state.remember_own_auto_stop("old", ACCOUNT, T0);
    for i in 0..150 {
        state.remember_own_auto_stop(&format!("new{i}"), ACCOUNT, T0 + 1.0 + f64::from(i));
    }
    let old = rcs(vec![stop("old", 58_000.0)]);
    state.keep_own_auto_stops_recorded(ACCOUNT, &old, T0 + 1_000.0);
    for i in 150..300 {
        state.remember_own_auto_stop(&format!("new{i}"), ACCOUNT, T0 + 2_000.0 + f64::from(i));
    }
    assert!(state.owns_auto_stop(&untagged(stop("old", 58_000.0)), &[], ACCOUNT, T0 + 3_000.0));
}

// TS: "adopts the older build's untagged whole stop: moves it and places no second one"
#[test]
fn adopts_the_older_builds_whole_stop_within_the_window() {
    let mut state = state();
    let orders = rcs(vec![untagged(stop("legacy", 57_000.0))]);
    state.adopt_legacy_auto_stops(ACCOUNT, "mexc", &orders, true, T0);
    assert!(state.owns_auto_stop(&orders[0], &orders, ACCOUNT, T0));
    // TS: "still adopts on an account first seen within the window"
    let second = rcs(vec![Order {
        id: "legacy2".into(),
        ..untagged(stop("legacy2", 57_000.0))
    }]);
    state.adopt_legacy_auto_stops(
        "second",
        "mexc",
        &second,
        true,
        T0 + LEGACY_ADOPTION_WINDOW_MS,
    );
    assert!(state.owns_auto_stop(&second[0], &second, "second", T0));
    // TS: "adopts nothing on an account first seen past the adoption window"
    state.adopt_legacy_auto_stops(
        "late",
        "mexc",
        &second,
        true,
        T0 + LEGACY_ADOPTION_WINDOW_MS + 1.0,
    );
    assert!(!state.owns_auto_stop(&second[0], &second, "late", T0));
}

// TS: NO_LEGACY_ADOPTION_VENUES — a whole stop there is the trader's (TEAL-939, TEAL-1150)
#[test]
fn adopts_no_whole_stop_where_it_could_be_the_traders() {
    for venue in [
        "woofi",
        "kodiakfi",
        "mode",
        "what",
        "woo",
        "blofin",
        "bitunix",
        "hyperliquid",
    ] {
        let mut state = state();
        let orders = rcs(vec![untagged(stop("traders", 57_000.0))]);
        state.adopt_legacy_auto_stops(ACCOUNT, venue, &orders, true, T0);
        assert!(
            !state.owns_auto_stop(&orders[0], &orders, ACCOUNT, T0),
            "{venue}"
        );
        // The account's one adoption is still spent, as on the web.
        state.adopt_legacy_auto_stops(ACCOUNT, "mexc", &orders, true, T0);
        assert!(
            !state.owns_auto_stop(&orders[0], &orders, ACCOUNT, T0),
            "{venue} adopted again"
        );
    }
}

// TS: markAutoStopOwnershipFresh — turned on in this build, nothing already there is adopted
#[test]
fn a_fresh_record_adopts_nothing() {
    let mut state = state();
    state.mark_auto_stop_ownership_fresh();
    let orders = rcs(vec![untagged(stop("legacy", 57_000.0))]);
    state.adopt_legacy_auto_stops(ACCOUNT, "mexc", &orders, true, T0);
    assert!(!state.owns_auto_stop(&orders[0], &orders, ACCOUNT, T0));
}

// TS: "owns a Partial at %s: %s" (CHANGES of 73801665, #2): leg memory and ids are per account
#[test]
fn owns_a_legs_partial_only_on_its_own_account() {
    let partial_at = |price| Order {
        extra: Some(OrderExtra {
            stop_scope: Some(crate::types::OrderStopScope::Position),
            conditional_order_price: None,
            filled_in_placement_units: None,
        }),
        amount: 0.001,
        remaining: 0.001,
        ..untagged(stop("theirs", price))
    };
    for (account, owned) in [("other", false), (ACCOUNT, true)] {
        let mut state = state();
        state.set_stored_owned(&json!({ "entries": { account: { "e1": 1 } }, "fresh": true }));
        let entry = Order {
            order_type: crate::types::OrderType::Limit,
            side: crate::types::OrderSide::Buy,
            ..untagged(stop("e1", 60_000.0))
        };
        let leg = leg("e1__stop_loss", "e1", 57_000.0);
        state.note_own_attached_legs(account, "bybit", &rcs(vec![entry, leg]), T0);
        let theirs = partial_at(57_000.0);
        assert_eq!(
            state.owns_auto_stop(&theirs, &[], ACCOUNT, T0),
            owned,
            "{account}"
        );
    }
}

// TS: "keeps the one a market entry left, whose leg no pass ever saw, across a reload" and
// "forgets a trade's legs once its side is seen flat, so the next trade's trader stop at that trigger stays theirs"
#[test]
fn hyrotrader_legs_own_the_full_row_until_the_side_is_seen_flat() {
    let mut state = state();
    state.mark_auto_stop_ownership_fresh();
    state.remember_own_auto_stop_leg(
        ACCOUNT,
        "hyrotrader",
        SYMBOL,
        PositionSide::Long,
        57_000.0,
        false,
        T0,
    );
    let full_row = Order {
        close: Some(true),
        ..untagged(stop("row", 57_000.0))
    };
    assert!(state.owns_auto_stop(&full_row, &[], ACCOUNT, T0 + 1.0));
    state.forget_own_auto_stop_legs(ACCOUNT, "hyrotrader", SYMBOL, PositionSide::Long, T0 + 2.0);
    assert!(!state.owns_auto_stop(&full_row, &[], ACCOUNT, T0 + 3.0));
    // only a leg it retires writes the flat key
    let changes = state.take_owned_changes().len();
    state.forget_own_auto_stop_legs(ACCOUNT, "hyrotrader", SYMBOL, PositionSide::Long, T0 + 4.0);
    assert_eq!(state.take_owned_changes().len(), 0);
    assert!(changes > 0);
}

// TS: autoStopOwnershipPending — settles once a read started 12 s after the stop appeared, or gives up at 30 s
#[test]
fn ownership_settles_on_a_late_enough_read_or_gives_up() {
    let mut state = state();
    state.mark_auto_stop_ownership_fresh();
    state.set_auto_stop_owned_reader(true);
    let order = untagged(stop("x", 57_000.0));
    assert_eq!(
        state.auto_stop_ownership_pending(&order, ACCOUNT, "mexc", T0),
        Some(OWNERSHIP_SETTLE_MS)
    );
    assert!(state.take_ownership_reads().is_empty());
    let pending =
        state.auto_stop_ownership_pending(&order, ACCOUNT, "mexc", T0 + OWNERSHIP_SETTLE_MS);
    assert_eq!(pending, Some(500.0));
    let reads = state.take_ownership_reads();
    assert_eq!(reads.len(), 1);
    state.fold_server_record(reads[0], Some(&json!({})));
    assert_eq!(
        state.auto_stop_ownership_pending(&order, ACCOUNT, "mexc", T0 + OWNERSHIP_SETTLE_MS + 1.0),
        None
    );
    // with no reader the wait runs to the give-up
    let mut state = super::super::fixtures::state();
    state.mark_auto_stop_ownership_fresh();
    assert!(
        state
            .auto_stop_ownership_pending(&order, ACCOUNT, "mexc", T0)
            .is_some()
    );
    assert!(
        state
            .auto_stop_ownership_pending(&order, ACCOUNT, "mexc", T0 + OWNERSHIP_GIVE_UP_MS - 1.0)
            .is_some()
    );
    assert_eq!(
        state.auto_stop_ownership_pending(&order, ACCOUNT, "mexc", T0 + OWNERSHIP_GIVE_UP_MS),
        None
    );
    // a tagged stop, or Hyperliquid's (they carry their tag), is never pending
    assert_eq!(
        state.auto_stop_ownership_pending(&stop("t", 57_000.0), ACCOUNT, "mexc", T0),
        None
    );
    assert_eq!(
        state.auto_stop_ownership_pending(&order, ACCOUNT, "hyperliquid", T0),
        None
    );
}

// TS: "runs auto stop loss on the other side only, and shows the chip only while auto stop loss is on"
#[test]
fn an_excluded_side_runs_auto_stop_loss_off() {
    let mut state = state();
    let market = market();
    state.set_auto_stop_exclusions(&[SideRef {
        account: ACCOUNT.into(),
        symbol: SYMBOL.into(),
        side: PositionSide::Long,
    }]);
    assert!(!state.auto_stop_active_for_side(ACCOUNT, Some(&market), "bybit", PositionSide::Long));
    assert!(state.auto_stop_active_for_side(ACCOUNT, Some(&market), "bybit", PositionSide::Short));
    assert!(state.shows_auto_stop_excluded(ACCOUNT, SYMBOL, PositionSide::Long));
    assert!(!state.shows_auto_stop_excluded(ACCOUNT, SYMBOL, PositionSide::Short));
    state.mode.auto_stop_loss = false;
    assert!(!state.shows_auto_stop_excluded(ACCOUNT, SYMBOL, PositionSide::Long));
}

// TS: "forgets one side, all marks, and every mark when the mode turns off"
#[test]
fn forgets_one_side_then_every_mark() {
    let mut state = state();
    let side = |symbol: &str, side| SideRef {
        account: ACCOUNT.into(),
        symbol: symbol.into(),
        side,
    };
    state.set_auto_stop_exclusions(&[
        side(SYMBOL, PositionSide::Long),
        side(SYMBOL, PositionSide::Short),
        side("ETHUSDT", PositionSide::Long),
    ]);
    state.forget_auto_stop_exclusion(ACCOUNT, SYMBOL, PositionSide::Long);
    assert!(!state.is_auto_stop_excluded(ACCOUNT, SYMBOL, PositionSide::Long));
    assert!(state.is_auto_stop_excluded(ACCOUNT, SYMBOL, PositionSide::Short));
    state.forget_auto_stop_exclusions();
    assert!(!state.is_auto_stop_excluded(ACCOUNT, SYMBOL, PositionSide::Short));
    assert!(state.excluded().is_empty());
}

// TS: "keeps the marks of an earlier turn-on, and tells the trader only about new ones" /
// "drops a mark left by an aborted turn-on when turning on from off"
#[test]
fn marks_add_while_on_and_replace_while_off() {
    let mut state = state();
    let side = |symbol: &str| SideRef {
        account: ACCOUNT.into(),
        symbol: symbol.into(),
        side: PositionSide::Long,
    };
    assert_eq!(
        state.set_auto_stop_exclusions(&[side("A")]),
        vec![side("A")]
    );
    assert_eq!(
        state.set_auto_stop_exclusions(&[side("A"), side("B")]),
        vec![side("B")]
    );
    assert_eq!(
        state.auto_stop_excluded_symbols(ACCOUNT),
        vec!["A".to_owned(), "B".to_owned()]
    );
    state.mode.auto_stop_loss = false;
    state.set_auto_stop_exclusions(&[side("C")]);
    assert_eq!(
        state.auto_stop_excluded_symbols(ACCOUNT),
        vec!["C".to_owned()]
    );
}

// TS: coreBookOf — "drops only the trader's exit stops from the core's book, never auto stop loss's own"
#[test]
fn the_core_book_drops_only_the_traders_exit_stops() {
    let state = state();
    let orders = rcs(vec![
        stop("ours", 57_000.0),
        untagged(stop("theirs", 56_000.0)),
        entry("entry", None),
    ]);
    let live = book(&orders, percent(1.0));
    let core = state.core_book_of(&live, ACCOUNT, SYMBOL, PositionSide::Long, None, T0);
    let ids: Vec<_> = core.orders.iter().map(|o| o.id.clone()).collect();
    assert_eq!(ids, vec!["ours".to_owned(), "entry".to_owned()]);
    assert!(Rc::ptr_eq(&core.orders[0], &orders[0]));
    // TS (CHANGES of 73801665): "keeps the trader's Full slot on a Full-stop venue"
    let slot = rcs(vec![full("slot", 56_000.0)]);
    let mut fresh = super::super::fixtures::state();
    fresh.mark_auto_stop_ownership_fresh();
    let kept = fresh.core_book_of(
        &book(&slot, percent(1.0)),
        ACCOUNT,
        SYMBOL,
        PositionSide::Long,
        Some("bybit"),
        T0,
    );
    assert_eq!(kept.orders.len(), 1);
    let hidden = fresh.core_book_of(
        &book(&slot, percent(1.0)),
        ACCOUNT,
        SYMBOL,
        PositionSide::Long,
        None,
        T0,
    );
    assert!(hidden.orders.is_empty());
    const { assert!(!CORE_CREDITS_TRADER_STOPS) };
}

// TS: liquidationPriceOf / knownLiquidationPrice
#[test]
fn reads_a_known_liquidation_price_of_an_open_side() {
    let mut row = long(1.0);
    row.liquidation_price = Some(50_000.0);
    assert_eq!(
        liquidation_price_of(&[row.clone()], PositionSide::Long),
        Some(50_000.0)
    );
    assert_eq!(
        liquidation_price_of(&[row.clone()], PositionSide::Short),
        None
    );
    row.liquidation_price = Some(0.0);
    assert_eq!(liquidation_price_of(&[row], PositionSide::Long), None);
}

// TS: "owns a recorded entry's bracket as it owns a tagged one, and leaves the trader's alone"
// (enforcedRiskAutoStop.traderStops.test.ts), with `ownsStop` beside it
#[test]
fn owns_a_recorded_entrys_bracket_as_a_tagged_one_and_leaves_the_traders_alone() {
    let mut state = state();
    let bracketed = |order: Order| Order {
        stop_loss: Some(59_269.2),
        ..order
    };
    let untagged_entry = bracketed(entry("e1", None));
    let tag = stop("tagged", 59_000.0).client_order_id;
    let tagged_entry = bracketed(entry("e2", tag.as_deref()));
    let own_stop = stop("own", 59_000.0);
    let traders_stop = untagged(stop("manual", 59_000.0));
    let orders = rcs(vec![
        untagged_entry.clone(),
        tagged_entry.clone(),
        own_stop.clone(),
        traders_stop.clone(),
    ]);
    let options = |state: &AutoStopState| {
        state.auto_stop_options_of(ACCOUNT, &orders, &[], SYMBOL, PositionSide::Long, T0)
    };
    let owns_entry = |state: &AutoStopState, order: &Order| {
        (options(state).owns_entry_bracket.expect("always passed").0)(BracketEntry::Order(order))
    };
    assert!(!owns_entry(&state, &untagged_entry));
    assert!(owns_entry(&state, &tagged_entry));
    state.remember_own_auto_stop_entries(&["e1".to_string()], ACCOUNT, T0);
    assert!(owns_entry(&state, &untagged_entry));

    let owns_stop = options(&state).owns_stop.expect("always passed");
    assert!((owns_stop.0)(&own_stop));
    assert!(!(owns_stop.0)(&traders_stop));
}

// Rust only (TEAL-871, Codex r4 3): a resident remembers each of its stops by symbol and side as
// well as id, so another symbol's or side's order sharing that id is not its own. The control is
// the stop it placed, and the same id remembered without a scope, which stays account-wide.
#[test]
fn a_resident_owns_an_id_only_on_the_symbol_and_side_it_placed() {
    let mut resident = state().resident();
    resident.remember_own_auto_stop_on("auto-1", ACCOUNT, SYMBOL, PositionSide::Long, T0);
    let own = untagged(stop("auto-1", 57_000.0));
    assert!(resident.owns_auto_stop(&own, &[], ACCOUNT, T0), "control");
    let other_symbol = Order {
        symbol: "ETHUSDT".into(),
        ..own.clone()
    };
    assert!(!resident.owns_auto_stop(&other_symbol, &[], ACCOUNT, T0));
    let other_side = Order {
        side: OrderSide::Buy,
        ..own.clone()
    };
    assert!(!resident.owns_auto_stop(&other_side, &[], ACCOUNT, T0));
    let mut unscoped = state().resident();
    unscoped.remember_own_auto_stop("auto-1", ACCOUNT, T0);
    assert!(
        unscoped.owns_auto_stop(&other_symbol, &[], ACCOUNT, T0),
        "control: a record without a scope is the account's"
    );
    let mut page = state();
    page.remember_own_auto_stop_on("auto-1", ACCOUNT, SYMBOL, PositionSide::Long, T0);
    assert!(
        page.owns_auto_stop(&other_symbol, &[], ACCOUNT, T0),
        "control: the page's ownership is unchanged"
    );
}

// Rust only (#4464 CodeRabbit): on a venue whose ids repeat across symbols, two resident stops
// sharing an id are two stops: the second never moves the first's scope away, so both stay its
// own, and the id on a third symbol is still scoped elsewhere. The control is one stop.
#[test]
fn a_resident_owns_one_id_on_each_symbol_it_placed_it() {
    let mut resident = state().resident();
    let own = untagged(stop("77", 57_000.0));
    let second = Order {
        symbol: "ETHUSDT".into(),
        ..own.clone()
    };
    let third = Order {
        symbol: "SOLUSDT".into(),
        ..own.clone()
    };
    resident.remember_own_auto_stop_on("77", ACCOUNT, SYMBOL, PositionSide::Long, T0);
    assert!(
        !resident.owns_auto_stop(&second, &[], ACCOUNT, T0),
        "control: scoped to the first"
    );
    resident.remember_own_auto_stop_on("77", ACCOUNT, "ETHUSDT", PositionSide::Long, T0 + 1.0);
    assert!(
        resident.owns_auto_stop(&own, &[], ACCOUNT, T0 + 1.0),
        "the first stays its own"
    );
    assert!(resident.owns_auto_stop(&second, &[], ACCOUNT, T0 + 1.0));
    assert!(!resident.owns_auto_stop(&third, &[], ACCOUNT, T0 + 1.0));
    assert_eq!(resident.scoped_own_stops(ACCOUNT).count(), 2);
}

// Rust only (#4464 review A3): an id scoped to another symbol drops only its ownership there, never
// a disown: a tagged stop the trader took under a colliding id stays the trader's.
#[test]
fn a_resident_keeps_a_disown_on_an_id_scoped_elsewhere() {
    let other_symbol = Order {
        symbol: "ETHUSDT".into(),
        ..stop("77", 3_000.0)
    };
    let mut resident = state().resident();
    resident.remember_own_auto_stop_on("77", ACCOUNT, SYMBOL, PositionSide::Long, T0);
    assert!(
        resident.owns_auto_stop(&other_symbol, &[], ACCOUNT, T0),
        "control: its tag still names it"
    );
    resident.disown_auto_stops(&["77".into()], ACCOUNT, T0 + 10.0);
    assert!(!resident.owns_auto_stop(&other_symbol, &[], ACCOUNT, T0 + 10.0));
}

// Rust only (TEAL-871, Codex r4 4): a resident adopts no stop by its shape or price: neither an
// older build's whole stop nor a HyroTrader Full row at a recorded leg's trigger. The controls are
// the page's state, which adopts both as TS does.
#[test]
fn a_resident_adopts_no_stop_by_its_shape_or_price() {
    for resident in [false, true] {
        let fresh = || {
            if resident {
                state().resident()
            } else {
                state()
            }
        };
        let mut state = fresh();
        let orders = rcs(vec![untagged(stop("legacy", 57_000.0))]);
        state.adopt_legacy_auto_stops(ACCOUNT, "mexc", &orders, true, T0);
        assert_eq!(
            state.owns_auto_stop(&orders[0], &orders, ACCOUNT, T0),
            !resident,
            "legacy, resident {resident}"
        );
        let mut state = fresh();
        state.mark_auto_stop_ownership_fresh();
        state.remember_own_auto_stop_leg(
            ACCOUNT,
            "hyrotrader",
            SYMBOL,
            PositionSide::Long,
            57_000.0,
            false,
            T0,
        );
        let full_row = Order {
            close: Some(true),
            ..untagged(stop("row", 57_000.0))
        };
        assert_eq!(
            state.owns_auto_stop(&full_row, &[], ACCOUNT, T0 + 1.0),
            !resident,
            "leg, resident {resident}"
        );
    }
}

// Rust only (TEAL-871, Codex r4 1): the resident's scoped stops read back with the time each was
// remembered, for a rebuilt account's resident to take as its own; the page keeps none.
#[test]
fn a_residents_scoped_stops_read_back_for_its_successor() {
    let mut resident = state().resident();
    resident.remember_own_auto_stop_on("auto-1", ACCOUNT, SYMBOL, PositionSide::Long, T0);
    resident.remember_own_auto_stop_on("other", "second", SYMBOL, PositionSide::Short, T0);
    let kept: Vec<ScopedStop> = resident.scoped_own_stops(ACCOUNT).collect();
    assert_eq!(
        kept,
        [ScopedStop {
            id: "auto-1".into(),
            symbol: SYMBOL.into(),
            side: PositionSide::Long,
            at: T0,
        }]
    );
    let mut successor = state().resident();
    let own = untagged(stop("auto-1", 57_000.0));
    assert!(!successor.owns_auto_stop(&own, &[], ACCOUNT, T0), "control");
    for stop in kept {
        successor.remember_own_auto_stop_on(&stop.id, ACCOUNT, &stop.symbol, stop.side, stop.at);
    }
    assert!(successor.owns_auto_stop(&own, &[], ACCOUNT, T0));
}

// Rust only (TEAL-656): a held stop reads back at the time it was held, and one the trader took
// does not read back at all, whatever time their clock gave it (TEAL-931). The control was never held.
#[test]
fn a_resident_stop_reads_back_as_held_until_the_trader_takes_it() {
    let mut resident = state().resident();
    let scope = (SYMBOL, PositionSide::Long);
    resident.remember_own_auto_stop_on("auto-1", ACCOUNT, SYMBOL, PositionSide::Long, T0);
    let times = |state: &AutoStopState| -> Vec<f64> {
        state
            .scoped_own_stops(ACCOUNT)
            .map(|stop| stop.at)
            .collect()
    };
    assert_eq!(times(&resident), [T0]);
    resident.disown_auto_stops(&["auto-1".into()], ACCOUNT, T0 - 10.0);
    assert_eq!(times(&resident), [T0], "control: an older disown");
    resident.reconcile_held_auto_stop("auto-1", ACCOUNT, scope, T0);
    assert!(times(&resident).is_empty(), "read back from a hold");
    for claimed in [T0 - 10.0, T0 + 30.0] {
        let mut resident = state().resident();
        resident.reconcile_held_auto_stop("auto-1", ACCOUNT, scope, T0);
        assert_eq!(times(&resident), [T0]);
        resident.disown_auto_stops(&["auto-1".into()], ACCOUNT, claimed);
        assert!(times(&resident).is_empty(), "claimed at {claimed}");
    }
}

// Rust only (#4464 review A6): a resident stop still resting keeps its scope however many ids the
// resident remembers after it, as its account-wide record is kept fresh, so another symbol's order
// sharing its id never becomes its own once the scoped map is full. The control is the same stop
// before the map fills.
#[test]
fn a_resting_resident_stop_keeps_its_scope_past_the_cap() {
    let mut resident = state().resident();
    resident.remember_own_auto_stop_on("auto-1", ACCOUNT, SYMBOL, PositionSide::Long, T0);
    let own = untagged(stop("auto-1", 57_000.0));
    let elsewhere = Order {
        symbol: "ETHUSDT".into(),
        ..own.clone()
    };
    assert!(
        !resident.owns_auto_stop(&elsewhere, &[], ACCOUNT, T0),
        "control"
    );
    let resting = rcs(vec![own.clone()]);
    for i in 0..MAX_RECORDED_PER_ACCOUNT {
        let at = T0 + 1.0 + i as f64;
        resident.remember_own_auto_stop_on(
            &format!("n{i}"),
            ACCOUNT,
            SYMBOL,
            PositionSide::Long,
            at,
        );
        resident.keep_own_auto_stops_recorded(ACCOUNT, &resting, at);
    }
    let now = T0 + 1.0 + MAX_RECORDED_PER_ACCOUNT as f64;
    assert!(resident.owns_auto_stop(&own, &resting, ACCOUNT, now));
    assert!(!resident.owns_auto_stop(&elsewhere, &[], ACCOUNT, now));
}

/// TS `slotStop('bitunix', id, price)`: the trader's whole stop, as Bitunix lists it.
fn bitunix_slot(id: &str, price: f64) -> Order {
    untagged(stop(id, price))
}

fn state_with(owned: serde_json::Value) -> AutoStopState {
    AutoStopState::new(mode(), &owned, &json!({}), &json!({}))
}

// TS: "keeps its own stop on Bitunix when a take profit joins and leaves, and not one the trader then sets"
#[test]
fn bitunix_keeps_its_own_stop_under_both_names() {
    let alone = Rc::new(bitunix_slot("77", 58_000.0));
    let paired = Rc::new(bitunix_slot("77__9__sl", 58_000.0));
    let mut state = state_with(json!({ "fresh": true, "ids": { ACCOUNT: { "77": 1 } } }));
    assert!(keeps_full_stop_on("bitunix"));
    assert!(is_full_slot_stop(&paired, "bitunix"));
    assert!(state.owns_auto_stop(&paired, std::slice::from_ref(&paired), ACCOUNT, T0));
    let leg_only = bitunix_slot("77__sl", 58_000.0);
    assert!(!state.owns_auto_stop(&leg_only, &[], ACCOUNT, T0));
    // newer placements do not push it out of the record while it rests under its other name
    let mut ids = serde_json::Map::from_iter([("77".to_owned(), json!(1))]);
    for i in 0..MAX_RECORDED_PER_ACCOUNT - 1 {
        ids.insert(format!("n{i}"), json!(i + 2));
    }
    let mut renewed = state_with(json!({ "fresh": true, "ids": { ACCOUNT: ids } }));
    renewed.keep_own_auto_stops_recorded(ACCOUNT, std::slice::from_ref(&paired), T0);
    assert_eq!(
        recorded_at(renewed.owned(), OwnedMap::Ids, ACCOUNT, "77"),
        Some(T0)
    );
    state.note_trader_full_stop(
        ACCOUNT,
        std::slice::from_ref(&paired),
        SYMBOL,
        PositionSide::Long,
        "bitunix",
        T0,
    );
    assert!(!state.owns_auto_stop(&paired, std::slice::from_ref(&paired), ACCOUNT, T0));
    let mut state = state_with(json!({ "fresh": true, "ids": { ACCOUNT: { "77": 1 } } }));
    state.note_trader_full_stop(ACCOUNT, &[alone], SYMBOL, PositionSide::Long, "bitunix", T0);
    assert!(!state.owns_auto_stop(&paired, std::slice::from_ref(&paired), ACCOUNT, T0));
}

// TS: "keeps being moved by the id it was recorded under before its take profit was cancelled"
#[test]
fn a_pairs_stop_is_known_by_both_names_after_its_take_profit_went() {
    for (recorded, listed) in [("7__stop_loss", "7"), ("7", "7__stop_loss")] {
        let stop = Rc::new(untagged(stop(listed, 58_000.0)));
        let open = std::slice::from_ref(&stop);
        let mut state = state_with(json!({ "fresh": true, "ids": { ACCOUNT: { recorded: 1 } } }));
        assert!(state.owns_auto_stop(&stop, open, ACCOUNT, T0));
        state.disown_auto_stops(&[recorded.to_owned()], ACCOUNT, T0);
        assert!(!state.owns_auto_stop(&stop, open, ACCOUNT, T0));
    }
    // neither the take profit's name nor another order's
    let state =
        state_with(json!({ "ids": { ACCOUNT: { "7__take_profit": 1, "8__stop_loss": 1 } } }));
    assert!(!state.owns_auto_stop(&untagged(stop("7", 58_000.0)), &[], ACCOUNT, T0));
}

// TS: "never claims a whole stop on Bitunix by the price of its own entry's stop, which stays a sized one"
#[test]
fn bitunix_never_claims_a_whole_stop_by_an_entrys_price() {
    let mut state = state();
    let theirs = Rc::new(bitunix_slot("theirs", 58_000.0));
    state.remember_own_auto_stop_leg(
        ACCOUNT,
        "bitunix",
        SYMBOL,
        PositionSide::Long,
        58_000.0,
        false,
        T0,
    );
    assert!(!state.owns_auto_stop(&theirs, std::slice::from_ref(&theirs), ACCOUNT, T0));
}

/// TEAL-936: Orderly lists an own entry's stop under the group its send answered with.
#[test]
fn orderly_owns_a_stop_under_an_own_entrys_group() {
    let grouped = Rc::new(Order {
        parent_id: Some("g1".into()),
        extra: Some(OrderExtra {
            stop_scope: Some(crate::types::OrderStopScope::Standalone),
            conditional_order_price: None,
            filled_in_placement_units: None,
        }),
        ..bitunix_slot("s1", 58_000.0)
    });
    let mut state = state();
    assert!(!state.owns_auto_stop(&grouped, std::slice::from_ref(&grouped), ACCOUNT, T0));
    state.remember_own_auto_stop_entries(&["g1".into()], ACCOUNT, T0);
    assert!(state.owns_auto_stop(&grouped, std::slice::from_ref(&grouped), ACCOUNT, T0));
    assert!(is_full_slot_stop(&grouped, "woofi"));
}

/// A claim on Bitunix's plain id also protects the paired stop, even on a slow browser clock.
#[test]
fn a_restored_hold_never_retakes_a_bitunix_stop_the_trader_took() {
    let mut state = state();
    state.disown_auto_stops(&["77".into()], ACCOUNT, T0 + 10.0);
    state.reconcile_held_auto_stop(
        "77__9__sl",
        ACCOUNT,
        (SYMBOL, PositionSide::Long),
        T0 + 20.0,
    );
    let paired = Rc::new(bitunix_slot("77__9__sl", 58_000.0));
    assert!(!state.owns_auto_stop(&paired, std::slice::from_ref(&paired), ACCOUNT, T0 + 20.0));
    let mut state = state_with(json!({}));
    state.disown_auto_stops(&["77".into()], ACCOUNT, T0 - 10.0);
    state.reconcile_held_auto_stop(
        "77__9__sl",
        ACCOUNT,
        (SYMBOL, PositionSide::Long),
        T0 + 20.0,
    );
    assert!(!state.owns_auto_stop(&paired, std::slice::from_ref(&paired), ACCOUNT, T0 + 20.0));
    // the control: never claimed, it is the resident's
    let mut state = state_with(json!({}));
    state.reconcile_held_auto_stop(
        "77__9__sl",
        ACCOUNT,
        (SYMBOL, PositionSide::Long),
        T0 + 20.0,
    );
    assert!(state.owns_auto_stop(&paired, std::slice::from_ref(&paired), ACCOUNT, T0 + 20.0));
}

/// TEAL-931 (review B of #4479): a page disowns a slot as it sends the trader's stop and owns it
/// again once the exchange refuses that. A claim made after that one counts again.
#[test]
fn a_claim_the_page_took_back_no_longer_vetoes_a_held_stop() {
    let paired = Rc::new(bitunix_slot("77__9__sl", 58_000.0));
    let owns = |state: &AutoStopState| {
        state.owns_auto_stop(&paired, std::slice::from_ref(&paired), ACCOUNT, T0 + 90.0)
    };
    let copy = |claimed: f64, own: Option<f64>| {
        let mut copy = json!({ "disowned": { ACCOUNT: { "77": claimed, "77__9__sl": claimed } } });
        if let Some(own) = own {
            copy["ids"] = json!({ ACCOUNT: { "77": own, "77__9__sl": own } });
        }
        copy
    };
    for settles_last in [false, true] {
        let mut state = state();
        let settle = |state: &mut AutoStopState| {
            let scope = (SYMBOL, PositionSide::Long);
            state.reconcile_held_auto_stop("77__9__sl", ACCOUNT, scope, T0);
        };
        if !settles_last {
            settle(&mut state);
        }
        // the page's clock is behind the box's
        state.merge_stored_owned(&copy(T0 - 60.0, None), ACCOUNT);
        if !settles_last {
            assert!(!owns(&state), "claimed");
        }
        state.merge_stored_owned(&copy(T0 - 60.0, Some(T0 - 50.0)), ACCOUNT);
        if settles_last {
            settle(&mut state);
        }
        assert!(owns(&state), "taken back, settles last {settles_last}");
        // a copy saved in between arrives late
        state.merge_stored_owned(&copy(T0 - 60.0, None), ACCOUNT);
        assert!(owns(&state));
        state.merge_stored_owned(&copy(T0 - 40.0, None), ACCOUNT);
        assert!(!owns(&state), "claimed again, on the same slow clock");
    }
}

/// TEAL-931: a trader's whole stop that was refused gives the slot back, a confirmed hold's too, but
/// never a stop the trader's own client claimed.
#[test]
fn a_refused_take_gives_the_stop_back_unless_the_trader_claimed_it() {
    for claimed in [false, true] {
        let mut state = state();
        let scope = (SYMBOL, PositionSide::Long);
        state.reconcile_held_auto_stop("77__9__sl", ACCOUNT, scope, T0);
        state.disown_auto_stops(&["77__9__sl".into()], ACCOUNT, T0 + 10.0);
        if claimed {
            let claim = json!({ "disowned": { ACCOUNT: { "77": T0 + 15.0 } } });
            state.merge_stored_owned(&claim, ACCOUNT);
        }
        state.reown_after_refused_take("77__9__sl", ACCOUNT, scope, T0 + 10.0, T0 + 20.0);
        let paired = Rc::new(bitunix_slot("77__9__sl", 58_000.0));
        assert_eq!(
            state.owns_auto_stop(&paired, std::slice::from_ref(&paired), ACCOUNT, T0 + 20.0),
            !claimed
        );
    }
}

fn legs_of(state: &AutoStopState) -> BTreeMap<String, f64> {
    state
        .owned()
        .legs
        .as_ref()
        .and_then(|legs| legs.get(ACCOUNT))
        .cloned()
        .unwrap_or_default()
}

// TS: keepOwnSlotTriggerRecorded (TEAL-936, TEAL-940): an open Orderly side's own stop keeps only
// its current trigger, a sent entry's price unshown within the wait, and marks a sent price shown
#[test]
fn keeps_only_the_own_slot_trigger_and_a_pending_send() {
    let own = stop("own", 58_000.0);
    let key = |rest: &str| format!("{SYMBOL}|long|{rest}");
    // an entry sent at 57,000 a second ago: its stop may still show there
    let mut state = state_with(json!({ "legs": { ACCOUNT: {
        key("57000"): T0 - 1_000.0, key("sent|57000"): T0 - 1_000.0,
    } } }));
    state.keep_own_slot_trigger_recorded(
        ACCOUNT,
        "woofi",
        &[],
        SYMBOL,
        PositionSide::Long,
        Some(&own),
        T0,
    );
    let legs = legs_of(&state);
    assert_eq!(legs[&key("flat")], T0 - 1.0);
    assert_eq!(legs[&key("58000")], T0);
    assert_eq!(legs[&key("57000")], T0);

    // past the wait, and stamped by a clock 5 s ahead: the flat mark lands past it, so it is forgotten
    let mut state = state_with(json!({ "legs": { ACCOUNT: {
        key("57000"): T0 + 5_000.0, key("sent|57000"): T0 - 40_000.0,
    } } }));
    state.keep_own_slot_trigger_recorded(
        ACCOUNT,
        "woofi",
        &[],
        SYMBOL,
        PositionSide::Long,
        Some(&own),
        T0,
    );
    let legs = legs_of(&state);
    assert_eq!(legs[&key("flat")], T0 + 5_001.0);
    assert_eq!(legs[&key("58000")], T0 + 5_002.0);
    assert_eq!(legs[&key("57000")], T0 + 5_000.0);

    // its own stop seen at the price an entry was sent with: that send is shown
    let mut state = state_with(json!({ "legs": { ACCOUNT: {
        key("58000"): T0 - 1_000.0, key("sent|58000"): T0 - 1_000.0,
    } } }));
    state.keep_own_slot_trigger_recorded(
        ACCOUNT,
        "woofi",
        &[],
        SYMBOL,
        PositionSide::Long,
        Some(&own),
        T0,
    );
    let legs = legs_of(&state);
    assert_eq!(legs[&key("shown|58000")], T0);
    assert_eq!(
        legs[&key("58000")],
        T0 - 1_000.0,
        "nothing else is rewritten"
    );
    // Bybit's slot keeps its id: nothing is recorded there
    let mut state = state_with(json!({}));
    state.keep_own_slot_trigger_recorded(
        ACCOUNT,
        "bybit",
        &[],
        SYMBOL,
        PositionSide::Long,
        Some(&own),
        T0,
    );
    assert!(legs_of(&state).is_empty());
}

// TS: "never adopts the trader's trailing stop on OKX as an older build's" (TEAL-939)
#[test]
fn okx_never_adopts_a_trailing_stop() {
    let trailing = Rc::new(Order {
        order_type: OrderType::TrailingStopLoss,
        ..untagged(stop("7_tsl", 59_000.0))
    });
    for venue in ["okx", "okxdemo", "okxeu", "okxeudemo"] {
        assert!(!is_full_slot_stop(&trailing, venue));
        let mut state = state();
        let orders = std::slice::from_ref(&trailing);
        state.adopt_legacy_auto_stops(ACCOUNT, venue, orders, true, T0);
        assert!(!state.owns_auto_stop(&trailing, orders, ACCOUNT, T0));
    }
}

// TEAL-939: on WOO a sent entry's price names its whole stop only within the send's wait, never one
// beside a stop of ours, and never for a resident
#[test]
fn woo_takes_only_a_just_sent_entrys_stop_by_price() {
    let shown = Rc::new(untagged(stop("77", 58_000.0)));
    let own = Rc::new(stop("own", 58_500.0));
    let adopted = |mut state: AutoStopState, beside_own: bool, wait: f64| {
        state.remember_own_auto_stop_leg(
            ACCOUNT,
            "woo",
            SYMBOL,
            PositionSide::Long,
            58_000.0,
            false,
            T0,
        );
        let mut orders = vec![Rc::clone(&shown)];
        if beside_own {
            orders.push(Rc::clone(&own));
        }
        state.adopt_own_legs_after_fill(ACCOUNT, "woo", &orders, T0 + wait);
        state.owns_auto_stop(&shown, &orders, ACCOUNT, T0 + wait)
    };
    assert!(adopted(state(), false, 1_000.0));
    assert!(!adopted(state(), true, 1_000.0));
    assert!(!adopted(state(), false, 10.0 * 60_000.0));
    assert!(!adopted(state().resident(), false, 1_000.0));
}

#[test]
fn blofin_lists_a_stop_under_its_pairs_id() {
    assert_eq!(stop_row_id("blofin", "92"), "92__stop_loss");
    assert_eq!(stop_row_id("blofin", "92__stop_loss"), "92__stop_loss");
    assert_eq!(stop_row_id("woo", "92"), "92");
}

/// Ours resting whole on `venue` under `id`, as a take profit of `amount` sent now finds it.
fn beside_take_profit(
    state: &AutoStopState,
    venue: &str,
    orders: &[Rc<Order>],
    take_profit: (f64, bool),
) -> Option<String> {
    let side = PositionSide::Long;
    state
        .own_stop_beside_new_take_profit(ACCOUNT, venue, orders, SYMBOL, side, take_profit, T0)
        .map(|own| own.id.clone())
}

// TS: "keeps auto stop loss’s whole stop its own once a take profit joins it" (TEAL-939, TEAL-1060)
#[test]
fn a_stop_placed_again_with_a_take_profit_stays_ours() {
    for (venue, id, answer, again) in [
        ("woo", "slot", vec!["88", "89", "87"], "89"),
        ("blofin", "91__stop_loss", vec!["92"], "92__stop_loss"),
    ] {
        let own = Rc::new(untagged(stop(id, 58_000.0)));
        let answer: Vec<String> = answer.into_iter().map(str::to_owned).collect();
        // whether the row that shows `wait` later at `price` is ours, disowned meanwhile or not
        let ours = |state: AutoStopState, price: f64, wait: f64, disowned: bool| {
            let mut state = state;
            state.remember_own_auto_stop_on(id, ACCOUNT, SYMBOL, PositionSide::Long, T0 - 1.0);
            if disowned {
                state.disown_auto_stops(&[id.to_owned()], ACCOUNT, T0);
            }
            state.note_own_stop_placed_again(ACCOUNT, venue, &own, &answer, T0);
            let row = [Rc::new(untagged(stop(again, price)))];
            state.adopt_own_stops_placed_again(ACCOUNT, venue, &row, T0 + wait);
            state.owns_auto_stop(&row[0], &row, ACCOUNT, T0 + wait)
        };
        assert!(ours(state(), 58_000.0, 1_000.0, false), "{venue}");
        assert!(
            ours(state().resident(), 58_000.0, 1_000.0, false),
            "{venue}"
        );
        assert!(!ours(state(), 57_000.0, 1_000.0, false), "{venue}: price");
        assert!(!ours(state(), 58_000.0, 30_000.0, false), "{venue}: late");
        assert!(!ours(state(), 58_000.0, 1_000.0, true), "{venue}: taken");
    }
}

#[test]
fn only_our_one_whole_stop_joins_a_whole_take_profit() {
    let own = Rc::new(stop("own", 58_000.0));
    let theirs = Rc::new(untagged(stop("theirs", 57_000.0)));
    let whole = (0.0, false);
    for venue in ["woo", "blofin"] {
        let beside = |orders: &[Rc<Order>], take_profit| {
            beside_take_profit(&state(), venue, orders, take_profit)
        };
        let ours = std::slice::from_ref(&own);
        assert_eq!(beside(ours, whole).as_deref(), Some("own"), "{venue}");
        assert_eq!(beside(ours, (0.5, true)).as_deref(), Some("own"), "{venue}");
        assert_eq!(beside(ours, (0.5, false)), None, "{venue}: a sized one");
        assert_eq!(beside(std::slice::from_ref(&theirs), whole), None);
        assert_eq!(beside(&[own.clone(), theirs.clone()], whole), None);
    }
    // OKX rests a take profit beside the stop, which keeps its id
    let ours = std::slice::from_ref(&own);
    assert_eq!(beside_take_profit(&state(), "okx", ours, whole), None);
}

// TS (TEAL-1035): `'pending'` is no exclusion, and any reader sees which mark a side has
#[test]
fn a_pending_side_is_marked_but_not_excluded() {
    let mut state = state();
    state.set_auto_stop_excluded(
        &serde_json::json!({ACCOUNT: {SYMBOL: {"long": "pending", "short": "later"}}}),
    );
    let (long, short) = (PositionSide::Long, PositionSide::Short);
    assert!(state.is_auto_stop_exclusion_pending(ACCOUNT, SYMBOL, long));
    assert!(!state.is_auto_stop_excluded(ACCOUNT, SYMBOL, long));
    assert_eq!(state.exclusion_mark(ACCOUNT, SYMBOL, short), None);
    // an exclusion replaces the pending mark and is told as new
    let side = SideRef {
        account: ACCOUNT.into(),
        symbol: SYMBOL.into(),
        side: long,
    };
    assert_eq!(
        state.set_auto_stop_exclusions(std::slice::from_ref(&side)),
        vec![side]
    );
    assert!(state.is_auto_stop_excluded(ACCOUNT, SYMBOL, long));
    state.set_auto_stop_excluded(&serde_json::json!({ACCOUNT: {SYMBOL: {"long": "pending"}}}));
    state.forget_auto_stop_exclusion(ACCOUNT, SYMBOL, long);
    assert!(state.excluded().is_empty());
}

// TEAL-1039: only a page saves a mark's end, so a resident drops one it saw flat from each delivery
#[test]
fn a_resident_drops_a_mark_seen_flat_from_later_settings() {
    let long = PositionSide::Long;
    let marked = |mark: Value| json!({ACCOUNT: {SYMBOL: {"long": mark}}});
    let (pending, excluded) = (marked(json!("pending")), marked(json!(true)));
    let seen_flat = |stored: &Value| {
        let mut state = state().resident();
        state.set_auto_stop_excluded(stored);
        state.forget_auto_stop_exclusion(ACCOUNT, SYMBOL, long);
        state
    };
    let mark = |state: &AutoStopState| state.exclusion_mark(ACCOUNT, SYMBOL, long);
    for stored in [&pending, &excluded] {
        let mut state = seen_flat(stored);
        for _ in 0..3 {
            state.set_auto_stop_excluded(stored);
            assert_eq!(mark(&state), None, "{stored}");
        }
        // the settings dropped it: the same mark later is a new one
        state.set_auto_stop_excluded(&json!({}));
        state.set_auto_stop_excluded(stored);
        assert!(mark(&state).is_some(), "{stored}");

        // so is one after auto stop loss was off
        let mut state = seen_flat(stored);
        state.mode.auto_stop_loss = false;
        state.set_auto_stop_excluded(stored);
        state.mode.auto_stop_loss = true;
        state.set_auto_stop_excluded(stored);
        assert!(mark(&state).is_some(), "{stored}");
    }
    // a page judged the next trade past its max loss
    let mut state = seen_flat(&pending);
    state.set_auto_stop_excluded(&excluded);
    assert_eq!(mark(&state), Some(ExclusionMark::Excluded));
}

// TEAL-1043: a verdict stands until the settings say something newer
#[test]
fn a_residents_verdict_on_a_pending_side_outlives_redeliveries() {
    let long = PositionSide::Long;
    let marked = |mark: Value| json!({ACCOUNT: {SYMBOL: {"long": mark}}});
    let (pending, excluded) = (marked(json!("pending")), marked(json!(true)));
    let mark = |state: &AutoStopState| state.exclusion_mark(ACCOUNT, SYMBOL, long);
    for (past, held) in [(true, Some(ExclusionMark::Excluded)), (false, None)] {
        let mut state = state().resident();
        assert!(state.judges_pending());
        state.set_auto_stop_excluded(&pending);
        state.settle_pending_exclusion(ACCOUNT, SYMBOL, long, past);
        for _ in 0..2 {
            assert_eq!(mark(&state), held);
            state.set_auto_stop_excluded(&pending);
        }
        // the side closes: the settings' mark stays settled, whichever the verdict was
        state.forget_auto_stop_exclusion(ACCOUNT, SYMBOL, long);
        state.set_auto_stop_excluded(&pending);
        assert_eq!(mark(&state), None, "past {past}");

        // a page's word wins either way
        state.set_auto_stop_excluded(&excluded);
        assert_eq!(mark(&state), Some(ExclusionMark::Excluded));
        state.set_auto_stop_excluded(&json!({}));
        assert_eq!(mark(&state), None);
    }
}

// TS: "knows that stop by the id its send answered, and no other" (enforcedRiskAutoStop.restingEntryStop.test.ts)
#[test]
fn owns_okxs_stop_of_an_entry_by_the_id_its_send_answered() {
    let mut state = state();
    state.remember_own_auto_stop_entries(&["800".into(), "900".into()], ACCOUNT, T0);
    let leg = |id: &str| untagged(stop(id, 58_000.0));
    assert!(state.owns_auto_stop(&leg("900_sl"), &[], ACCOUNT, T0));
    assert!(!state.owns_auto_stop(&leg("901_sl"), &[], ACCOUNT, T0));
    assert!(!state.owns_auto_stop(&leg("900_sl"), &[], "another", T0));
    state.disown_auto_stops(&["900_sl".to_string()], ACCOUNT, T0 + 1.0);
    assert!(!state.owns_auto_stop(&leg("900_sl"), &[], ACCOUNT, T0));
}

// TS: "keeps it while the entry still rests, and removes it once that one is gone"
#[test]
fn okxs_stop_of_an_entry_is_that_entrys_while_an_own_entry_rests() {
    let mut state = state();
    state.remember_own_auto_stop_entries(&["800".into(), "900".into()], ACCOUNT, T0);
    let leg = Order {
        amount: 0.05,
        remaining: 0.05,
        ..untagged(stop("900_sl", 58_000.0))
    };
    let resting = rcs(vec![entry("800", None), leg.clone()]);
    assert!(state.is_resting_entry_stop(&leg, &resting, ACCOUNT));
    assert!(!state.is_resting_entry_stop(&leg, &resting[1..], ACCOUNT));
    let traders = rcs(vec![entry("801", None), leg.clone()]);
    assert!(!state.is_resting_entry_stop(&leg, &traders, ACCOUNT));
}
