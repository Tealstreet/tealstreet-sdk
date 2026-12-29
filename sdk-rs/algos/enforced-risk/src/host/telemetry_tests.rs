//! TS: autoStopTelemetry.test.ts (TEAL-631), on the record state alone. The maintainer's own
//! records are in `maintainer_tests.rs`.

use serde_json::json;

use super::*;
use crate::types::{AutoStopAt, AutoStopNone};

const K: &str = "owner\u{0}main\u{0}BTCUSDT\u{0}short";
const T0: f64 = 1_765_800_000_000.0;

fn side() -> AutoStopWhere {
    AutoStopWhere::of_key(K, "bybit").unwrap()
}

fn records(out: &[Event]) -> Vec<AutoStopRecord> {
    out.iter()
        .filter_map(|event| match event {
            Event::Record(record) => Some((**record).clone()),
            _ => None,
        })
        .collect()
}

fn budget(max_loss: f64, committed_loss: f64) -> Budget {
    let mut budget: Budget = serde_json::from_value(json!({
        "side": "short", "stopState": "none", "committedLoss": 0.0, "maxLoss": 0.0,
        "remaining": 0.0, "overBy": 0.0, "restingEntriesRisk": 0.0,
        "entriesBeyondLastStop": 0, "slices": []
    }))
    .unwrap();
    budget.max_loss = max_loss;
    budget.committed_loss = committed_loss;
    budget
}

fn no_fit() -> AutoStopDecision {
    let budget = budget(1000.0, f64::INFINITY);
    AutoStopDecision::of(
        &AutoStopOrRefused::None(AutoStopNone {
            reason: AutoStopNoneReason::NoFit,
            blocked_by: None,
            min_stop_distance_percent: None,
        }),
        DecisionInput {
            open: Some(true),
            position: Some((0.022, 47_300.0)),
            budget: Some(&budget),
            buffer_bps: Some(5.0),
            reference_price: Some(47_310.0),
            ..DecisionInput::default()
        },
    )
}

fn rejected() -> WriteAnswer {
    WriteAnswer::Failed {
        error: WriteError::of(
            &FailureFields {
                outcome: Some("rejected".into()),
                kind: Some("rejected".into()),
                code: None,
                venue_code: Some("110092".into()),
                ..FailureFields::default()
            },
            "TriggerPrice too far from mark price",
        ),
        may_have_taken_effect: false,
    }
}

// TS: "records a placement rejected with the venue code, message and retry"
#[test]
fn a_rejected_placement_keeps_its_venue_code_message_and_retry() {
    let (mut telemetry, mut out) = (AutoStopTelemetry::default(), Vec::new());
    let details = WriteDetails {
        price: Some(92_800.0),
        size: Some(0.0),
        ..WriteDetails::default()
    };
    telemetry.write_sent(
        K,
        &side(),
        WriteAction::Place,
        details.clone(),
        T0,
        &mut out,
    );
    telemetry.write_settled(
        K,
        &side(),
        WriteAction::Place,
        details,
        rejected(),
        T0,
        &mut out,
    );
    telemetry.retry(K, &side(), WriteAction::Place, 10_000.0, T0, &mut out);
    let values: Vec<_> = records(&out)
        .iter()
        .map(|record| serde_json::to_value(record).unwrap())
        .collect();
    assert_eq!(
        values[1],
        json!({
            "account": "main", "exchange": "bybit", "symbol": "BTCUSDT", "side": "short",
            "at": T0, "type": "write", "action": "place", "phase": "rejected",
            "price": 92_800.0, "size": 0.0,
            "error": {
                "outcome": "rejected", "kind": "rejected", "venueCode": "110092",
                "message": "TriggerPrice too far from mark price"
            }
        })
    );
    assert_eq!(values[0]["phase"], "sent");
    assert_eq!(values[2]["phase"], "retryScheduled");
    assert_eq!(values[2]["retryInMs"], 10_000.0);
    assert_eq!(values[2]["error"]["venueCode"], "110092");
    // the line every host logs carries the code, with nothing for a redactor to parse
    let line = records(&out)[1].diagnostic_line();
    assert!(line.starts_with("auto-sl write account=main "), "{line}");
    assert!(line.contains("error.venueCode=110092"), "{line}");
    assert!(!line.contains(['{', '}', '[', ']']), "{line}");
}

// TS: "records an unknown outcome as unknown, never rejected"
#[test]
fn an_unknown_outcome_is_unknown() {
    let (mut telemetry, mut out) = (AutoStopTelemetry::default(), Vec::new());
    let answer = WriteAnswer::Failed {
        error: WriteError::of(&FailureFields::default(), "timed out"),
        may_have_taken_effect: true,
    };
    let details = WriteDetails::default();
    telemetry.write_settled(
        K,
        &side(),
        WriteAction::Place,
        details,
        answer,
        T0,
        &mut out,
    );
    assert!(matches!(
        records(&out)[0].body,
        RecordBody::Write {
            phase: WritePhase::Unknown,
            ..
        }
    ));
}

// TS: "records a decision once until it changes, and a mark tick is not a change"
#[test]
fn a_decision_is_recorded_once_until_it_changes() {
    let (mut telemetry, mut out) = (AutoStopTelemetry::default(), Vec::new());
    telemetry.decision(K, &side(), no_fit(), T0, &mut out);
    let tick = AutoStopDecision {
        reference_price: Some(47_400.0),
        ..no_fit()
    };
    telemetry.decision(K, &side(), tick, T0, &mut out);
    assert_eq!(records(&out).len(), 1);
    let value = serde_json::to_value(&records(&out)[0]).unwrap();
    assert_eq!(
        value["decision"],
        json!({
            "result": "noFit", "open": true, "positionSize": 0.022, "entryPrice": 47_300.0,
            "referencePrice": 47_310.0, "maxLoss": 1000.0, "stopState": "none", "bufferBps": 5.0,
            "stops": 0, "whole": false
        }),
        "an unbounded committed loss is left out, never recorded as a number"
    );
    let priced = AutoStopDecision {
        result: DecisionResult::Price,
        price: Some(48_000.0),
        ..no_fit()
    };
    telemetry.decision(K, &side(), priced, T0, &mut out);
    assert_eq!(records(&out).len(), 2);
}

// TS: "does not record a new decision when only the balance-driven budget or a liquidation clamp moves"
#[test]
fn a_moving_budget_or_liquidation_clamp_is_no_new_decision() {
    let (mut telemetry, mut out) = (AutoStopTelemetry::default(), Vec::new());
    let clamped = |price: f64| {
        let budget = budget(100.0 + price * 0.37, price);
        AutoStopDecision::of(
            &AutoStopOrRefused::Price(AutoStopAt {
                price,
                clamped_by_liquidation: true,
                clamped_by_venue_band: false,
            }),
            DecisionInput {
                open: Some(true),
                budget: Some(&budget),
                stops: 1,
                whole: true,
                ..DecisionInput::default()
            },
        )
    };
    for pass in 0..20 {
        telemetry.decision(
            K,
            &side(),
            clamped(50_000.0 + f64::from(pass)),
            T0,
            &mut out,
        );
    }
    assert_eq!(records(&out).len(), 1);
    let at_max_loss = AutoStopDecision {
        via: Some(PriceVia::MaxLoss),
        ..clamped(49_000.0)
    };
    telemetry.decision(K, &side(), at_max_loss, T0, &mut out);
    assert_eq!(records(&out).len(), 2);
    // a price clamped to the venue's band follows the mark too
    for pass in 0..20 {
        let banded = AutoStopDecision {
            via: Some(PriceVia::VenueBand),
            price: Some(48_000.0 + f64::from(pass)),
            ..clamped(48_000.0)
        };
        telemetry.decision(K, &side(), banded, T0, &mut out);
    }
    assert_eq!(records(&out).len(), 3);
}

// TS: "says how a price was reached, reading a venue band clamp structurally"
#[test]
fn a_venue_band_clamp_is_named() {
    let decision = AutoStopDecision::of(
        &AutoStopOrRefused::Price(AutoStopAt {
            price: 1.0,
            clamped_by_liquidation: true,
            clamped_by_venue_band: true,
        }),
        DecisionInput::default(),
    );
    assert_eq!(decision.via, Some(PriceVia::VenueBand));
}

// TS: "records an unprotected window's start, one overdue and its end"
#[test]
fn a_window_starts_goes_overdue_once_and_ends() {
    let (mut telemetry, mut out) = (AutoStopTelemetry::default(), Vec::new());
    telemetry.decision(K, &side(), no_fit(), T0, &mut out);
    let details = WriteDetails::default();
    telemetry.write_settled(
        K,
        &side(),
        WriteAction::Place,
        details,
        rejected(),
        T0,
        &mut out,
    );
    telemetry.unprotected(K, &side(), UnprotectedReason::NoFit, T0, &mut out);
    // every later pass only updates the open window
    for tick in 1..50 {
        let now = T0 + f64::from(tick) * 100.0;
        telemetry.unprotected(
            K,
            &side(),
            UnprotectedReason::PlacementRejected,
            now,
            &mut out,
        );
        telemetry.overdue(now, &mut out);
    }
    assert_eq!(
        telemetry.next_overdue_at(),
        Some(T0 + UNPROTECTED_REPORT_AFTER_MS)
    );
    telemetry.overdue(T0 + UNPROTECTED_REPORT_AFTER_MS, &mut out);
    telemetry.overdue(T0 + 60_000.0, &mut out);
    assert_eq!(telemetry.next_overdue_at(), None);
    telemetry.protected(K, WindowEnd::StopLive, T0 + 61_000.0, &mut out);
    telemetry.protected(K, WindowEnd::StopLive, T0 + 62_000.0, &mut out);
    let windows: Vec<_> = records(&out)
        .into_iter()
        .filter(|record| matches!(record.body, RecordBody::Unprotected { .. }))
        .map(|record| serde_json::to_value(&record).unwrap())
        .collect();
    assert_eq!(windows.len(), 3, "{windows:#?}");
    assert_eq!(windows[0]["phase"], "start");
    assert_eq!(windows[0]["reason"], "noFit");
    assert_eq!(windows[0]["decision"]["result"], "noFit");
    assert_eq!(windows[1]["phase"], "overdue");
    assert_eq!(windows[1]["reason"], "placementRejected");
    assert_eq!(windows[1]["durationMs"], UNPROTECTED_REPORT_AFTER_MS);
    assert_eq!(windows[1]["lastError"]["venueCode"], "110092");
    assert_eq!(windows[2]["phase"], "end");
    assert_eq!(windows[2]["endReason"], "stopLive");
    assert_eq!(windows[2]["durationMs"], 61_000.0);
    assert!(records(&out).iter().any(AutoStopRecord::is_overdue));
}

// TS: "an early end sends nothing" (the Sentry sink's overdue)
#[test]
fn a_window_that_ends_early_is_never_overdue() {
    let (mut telemetry, mut out) = (AutoStopTelemetry::default(), Vec::new());
    telemetry.unprotected(K, &side(), UnprotectedReason::Placing, T0, &mut out);
    telemetry.protected(K, WindowEnd::StopLive, T0 + 3_000.0, &mut out);
    telemetry.overdue(T0 + 60_000.0, &mut out);
    assert!(!records(&out).iter().any(AutoStopRecord::is_overdue));
}

// TS: "ends an account's windows outside the symbols it keeps"
#[test]
fn an_account_ends_only_windows_off_its_kept_symbols() {
    let (mut telemetry, mut out) = (AutoStopTelemetry::default(), Vec::new());
    let eth = "owner\u{0}main\u{0}ETHUSDT\u{0}long";
    let other = "owner\u{0}alt\u{0}ETHUSDT\u{0}long";
    for k in [K, eth, other] {
        let at = AutoStopWhere::of_key(k, "bybit").unwrap();
        telemetry.unprotected(k, &at, UnprotectedReason::Placing, T0, &mut out);
    }
    out.clear();
    let keep = ["BTCUSDT".to_owned()].into_iter().collect();
    telemetry.end_windows("main", WindowEnd::Flat, Some(&keep), T0, &mut out);
    let ended: Vec<_> = records(&out).into_iter().map(|r| r.side.symbol).collect();
    assert_eq!(ended, ["ETHUSDT"]);
    assert_eq!(records(&out)[0].side.account, "main");
}

// TS: "a gate refusal carries its decision record"
#[test]
fn a_gate_refusal_carries_the_decision_window_and_last_error() {
    let (mut telemetry, mut out) = (AutoStopTelemetry::default(), Vec::new());
    telemetry.decision(K, &side(), no_fit(), T0, &mut out);
    let details = WriteDetails::default();
    telemetry.write_settled(
        K,
        &side(),
        WriteAction::Place,
        details,
        rejected(),
        T0,
        &mut out,
    );
    telemetry.unprotected(
        K,
        &side(),
        UnprotectedReason::PlacementRejected,
        T0,
        &mut out,
    );
    telemetry.gate_refusal(
        K,
        &side(),
        "Not even one lot fits",
        None,
        T0 + 5.0,
        &mut out,
    );
    let value = serde_json::to_value(records(&out).last().unwrap()).unwrap();
    assert_eq!(value["type"], "gateRefusal");
    assert_eq!(value["message"], "Not even one lot fits");
    assert_eq!(value["decision"]["result"], "noFit");
    assert_eq!(
        value["unprotected"],
        json!({"reason": "placementRejected", "startedAt": T0})
    );
    assert_eq!(value["lastError"]["venueCode"], "110092");
}

// TS: "tells a stop the venue removed from one auto stop loss cancelled"
#[test]
fn a_stop_gone_is_told_from_our_own_cancel_and_a_taken_over_stop_once() {
    let (mut telemetry, mut out) = (AutoStopTelemetry::default(), Vec::new());
    let stops = |ids: &[&str]| -> Vec<(String, bool, Option<f64>)> {
        ids.iter()
            .map(|id| ((*id).to_owned(), *id == "ours", Some(48_000.0)))
            .collect()
    };
    telemetry.observe_stops(
        K,
        &side(),
        &stops(&["ours", "theirs", "cut"]),
        true,
        Some(true),
        T0,
        &mut out,
    );
    telemetry.observe_stops(
        K,
        &side(),
        &stops(&["ours", "theirs", "cut"]),
        true,
        Some(true),
        T0,
        &mut out,
    );
    let cancel = WriteDetails {
        order_ids: Some(vec!["cut".into()]),
        ..WriteDetails::default()
    };
    telemetry.write_sent(K, &side(), WriteAction::Cancel, cancel, T0, &mut out);
    telemetry.observe_stops(
        K,
        &side(),
        &stops(&["theirs"]),
        true,
        Some(true),
        T0,
        &mut out,
    );
    let lifecycle: Vec<(String, String)> = records(&out)
        .into_iter()
        .filter_map(|record| match record.body {
            RecordBody::Lifecycle {
                event, order_id, ..
            } => Some((
                serde_json::to_value(event)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_owned(),
                order_id.unwrap(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        lifecycle,
        [
            ("adopted".to_owned(), "theirs".to_owned()),
            ("adopted".to_owned(), "cut".to_owned()),
            ("stopGone".to_owned(), "ours".to_owned()),
        ]
    );
}

// TS: "an acked placement's id is never a stop taken over"
#[test]
fn an_own_placement_is_never_adopted() {
    let (mut telemetry, mut out) = (AutoStopTelemetry::default(), Vec::new());
    let details = WriteDetails::default();
    let acked = WriteAnswer::Acked {
        ids: vec!["placed".into()],
    };
    telemetry.write_settled(K, &side(), WriteAction::Place, details, acked, T0, &mut out);
    let value = serde_json::to_value(&records(&out)[0]).unwrap();
    assert_eq!(value["orderIds"], json!(["placed"]));
    out.clear();
    let seen = [("placed".to_owned(), false, None)];
    telemetry.observe_stops(K, &side(), &seen, true, Some(true), T0, &mut out);
    assert!(records(&out).is_empty());
}

// TS: "scrubs credentials out of venue messages"
#[test]
fn credentials_never_reach_a_record() {
    let (mut telemetry, mut out) = (AutoStopTelemetry::default(), Vec::new());
    // built at run time: no key-shaped literal for the commit scan to flag
    let key: String = "aK0zbL1ycM2x".chars().cycle().take(36).collect();
    let sign: String = "0f9e".chars().cycle().take(20).collect();
    let message = format!(
        "denied https://api.bybit.com/v5/order/create?api_key={key}&sign={sign} apiKey: {key} {key}"
    );
    let answer = WriteAnswer::Failed {
        error: WriteError::of(&FailureFields::default(), &message),
        may_have_taken_effect: false,
    };
    let details = WriteDetails::default();
    telemetry.write_settled(
        K,
        &side(),
        WriteAction::Place,
        details,
        answer,
        T0,
        &mut out,
    );
    telemetry.lifecycle(
        K,
        &side(),
        LifecycleEvent::Warning,
        None,
        None,
        None,
        Some(&format!("secret={key}")),
        None,
        T0,
        &mut out,
    );
    telemetry.gate_refusal(K, &side(), &format!("token {key}"), None, T0, &mut out);
    for record in records(&out) {
        let text = format!(
            "{} {}",
            serde_json::to_string(&record).unwrap(),
            record.diagnostic_line()
        );
        assert!(!text.contains(&key), "{text}");
        assert!(!text.contains(&sign), "{text}");
    }
    let long = "the venue said no ".repeat(60);
    assert_eq!(scrubbed(&long).chars().count(), MAX_MESSAGE);
}

#[test]
fn a_side_is_read_from_its_venue_key() {
    assert_eq!(
        AutoStopWhere::of_key("o\u{0}acct\u{0}ETH-PERP\u{0}long", "hyperliquid"),
        Some(AutoStopWhere {
            account: "acct".into(),
            exchange: "hyperliquid".into(),
            symbol: "ETH-PERP".into(),
            side: PositionSide::Long,
        })
    );
    assert_eq!(AutoStopWhere::of_key("o\u{0}acct\u{0}ETH-PERP", "x"), None);
}

#[test]
fn a_reason_names_itself_as_it_serializes() {
    use UnprotectedReason::*;
    for reason in [
        PastMaxLoss,
        NoFit,
        Liquidation,
        Unknown,
        Flat,
        NotEnforced,
        StopLimit,
        PlacementRejected,
        AwaitingConfirmation,
        MoveFailed,
        Placing,
        BalanceUnread,
    ] {
        assert_eq!(serde_json::to_value(reason).unwrap(), reason.as_str());
    }
}

// #4311 review B #1: a trader's own bot re-placing its stop every few seconds, and cancels of
// orders never among the side's stops, leave the side no more entries than its live stops.
#[test]
fn a_side_keeps_no_memory_of_stops_gone_from_it() {
    const OTHER: &str = "owner\u{0}main\u{0}ETHUSDT\u{0}long";
    let other = AutoStopWhere::of_key(OTHER, "bybit").unwrap();
    let (mut telemetry, mut out) = (AutoStopTelemetry::default(), Vec::new());
    let foreign = [("held".to_owned(), false, Some(3_000.0))];
    telemetry.observe_stops(OTHER, &other, &foreign, true, Some(true), T0, &mut out);
    let on_side = |set: &BTreeSet<String>| set.iter().filter(|key| key.starts_with(K)).count();
    for cycle in 0..1_000 {
        let live = [
            ("ours".to_owned(), true, Some(48_000.0)),
            (format!("bot-{cycle}"), false, Some(47_900.0)),
        ];
        let extra = WriteDetails {
            order_ids: Some(vec![format!("tp-{cycle}")]),
            ..WriteDetails::default()
        };
        telemetry.write_sent(K, &side(), WriteAction::Cancel, extra, T0, &mut out);
        telemetry.observe_stops(K, &side(), &live, true, Some(true), T0, &mut out);
        assert!(on_side(&telemetry.adopted) <= live.len(), "{cycle}");
        assert!(on_side(&telemetry.cancelled) <= live.len(), "{cycle}");
        let gone = telemetry.adopted_gone.get(K).map_or(0, VecDeque::len);
        assert!(gone <= MAX_GONE_ADOPTED, "{cycle}");
    }
    let events = |wanted: LifecycleEvent| {
        records(&out)
            .into_iter()
            .filter(|record| {
                matches!(record.body, RecordBody::Lifecycle { event, .. } if event == wanted)
            })
            .count()
    };
    // each bot stop is taken over once and gone once it is replaced; nothing else changes
    assert_eq!(events(LifecycleEvent::Adopted), 1_001);
    assert_eq!(events(LifecycleEvent::StopGone), 999);
    // another side's stops are left alone: still held, so never adopted twice
    out.clear();
    telemetry.observe_stops(OTHER, &other, &foreign, true, Some(true), T0, &mut out);
    assert!(records(&out).is_empty());
    assert_eq!(telemetry.adopted.len(), 2);
}

// #4311 review B #2: the plain-venue-code filter is the crate's, so every host gets it.
#[test]
fn a_write_error_keeps_only_a_plain_venue_code() {
    let with = |code: &str| FailureFields {
        venue_code: Some(code.to_owned()),
        ..FailureFields::default()
    };
    for plain in ["110092", "102114", "E_RATE.limit-1", &"x".repeat(32)] {
        let error = WriteError::of(&with(plain), "refused");
        assert_eq!(error.fields.venue_code.as_deref(), Some(plain));
    }
    for odd in ["", "code=secret value", "k\u{e9}y", &"x".repeat(33)] {
        let error = WriteError::of(&with(odd), "refused");
        assert_eq!(error.fields.venue_code, None, "{odd}");
    }
}

fn lifecycle_events(out: &[Event]) -> Vec<(LifecycleEvent, String)> {
    records(out)
        .into_iter()
        .filter_map(|record| match record.body {
            RecordBody::Lifecycle {
                event, order_id, ..
            } => Some((event, order_id.unwrap_or_default())),
            _ => None,
        })
        .collect()
}

// #4311 review A: a stop the maintainer stops owning (a newer disowned record) or misses for a pass,
// and then sees again, is the same stop on the venue: gone once, never taken over twice.
#[test]
fn a_stop_that_leaves_the_side_and_returns_is_adopted_once() {
    let (mut telemetry, mut out) = (AutoStopTelemetry::default(), Vec::new());
    let held = [("x".to_owned(), false, Some(47_000.0))];
    telemetry.observe_stops(K, &side(), &held, true, Some(true), T0, &mut out);
    telemetry.observe_stops(K, &side(), &[], true, Some(true), T0, &mut out);
    telemetry.observe_stops(K, &side(), &held, true, Some(true), T0, &mut out);
    telemetry.observe_stops(K, &side(), &held, true, Some(true), T0, &mut out);
    assert_eq!(
        lifecycle_events(&out),
        [
            (LifecycleEvent::Adopted, "x".to_owned()),
            (LifecycleEvent::StopGone, "x".to_owned()),
        ]
    );
    // back on the side, it is live again rather than remembered as gone
    assert!(telemetry.adopted.contains(&format!("{K}\u{0}x")));
    assert!(telemetry.adopted_gone.get(K).is_none_or(VecDeque::is_empty));
}

// #4311 review B #1: an order list still loading, or a retained stale one, misses live stops. It
// records nothing and forgets nothing: no stopGone, no cancel consumed, no second adoption.
#[test]
fn an_incomplete_order_list_is_no_observation() {
    let (mut telemetry, mut out) = (AutoStopTelemetry::default(), Vec::new());
    let both = [
        ("x".to_owned(), false, Some(47_000.0)),
        ("cut".to_owned(), true, Some(47_500.0)),
    ];
    telemetry.observe_stops(K, &side(), &both, true, Some(true), T0, &mut out);
    let cancel = WriteDetails {
        order_ids: Some(vec!["cut".into()]),
        ..WriteDetails::default()
    };
    telemetry.write_sent(K, &side(), WriteAction::Cancel, cancel, T0, &mut out);
    out.clear();
    let before = (
        telemetry.seen_stops.clone(),
        telemetry.adopted.clone(),
        telemetry.adopted_gone.clone(),
        telemetry.cancelled.clone(),
    );
    telemetry.observe_stops(K, &side(), &[], false, Some(true), T0, &mut out);
    let partial = [("y".to_owned(), false, Some(46_000.0))];
    telemetry.observe_stops(K, &side(), &partial, false, Some(true), T0, &mut out);
    assert!(records(&out).is_empty());
    let after = (
        telemetry.seen_stops.clone(),
        telemetry.adopted.clone(),
        telemetry.adopted_gone.clone(),
        telemetry.cancelled.clone(),
    );
    assert_eq!(before, after);
    // once the list is whole again, our cancel is still ours and the stop is still adopted once
    telemetry.observe_stops(K, &side(), &both[..1], true, Some(true), T0, &mut out);
    assert!(records(&out).is_empty());
}

// TEAL-1036: an amend the venue answers with a new order (Bitget UTA) is the same stop: neither gone
// nor taken over. The control is the same change without that answer.
#[test]
fn a_stop_its_amend_replaced_is_neither_gone_nor_adopted() {
    let seen = |id: &str| [(id.to_owned(), false, Some(47_000.0))];
    for replaced in [true, false] {
        let (mut telemetry, mut out) = (AutoStopTelemetry::default(), Vec::new());
        telemetry.observe_stops(K, &side(), &seen("old"), true, Some(true), T0, &mut out);
        out.clear();
        if replaced {
            telemetry.stop_replaced(K, "old", ["new".to_owned()]);
        }
        // the old row may outlive the answer by a frame
        telemetry.observe_stops(K, &side(), &seen("old"), true, Some(true), T0, &mut out);
        telemetry.observe_stops(K, &side(), &seen("new"), true, Some(true), T0, &mut out);
        let expected = [
            (LifecycleEvent::StopGone, "old".to_owned()),
            (LifecycleEvent::Adopted, "new".to_owned()),
        ];
        let expected = if replaced { &[][..] } else { &expected[..] };
        assert_eq!(lifecycle_events(&out), expected);
    }
}

// TEAL-1036: a stop that closed the whole position before the next round leaves no side for a pass to
// observe, so it is recorded gone as the side is forgotten. One we cancelled is not, nor is any while
// the order list is incomplete.
#[test]
fn a_stop_that_closed_its_position_is_recorded_gone() {
    let both = [
        ("hit".to_owned(), true, Some(47_000.0)),
        ("cut".to_owned(), true, Some(47_500.0)),
    ];
    let (mut telemetry, mut out) = (AutoStopTelemetry::default(), Vec::new());
    let account = side().account;
    telemetry.lifecycle(
        K,
        &side(),
        LifecycleEvent::Warning,
        None,
        None,
        None,
        Some("seen"),
        None,
        T0,
        &mut out,
    );
    telemetry.observe_stops(K, &side(), &both, true, Some(true), T0, &mut out);
    let cancel = WriteDetails {
        order_ids: Some(vec!["cut".into()]),
        ..WriteDetails::default()
    };
    telemetry.write_sent(K, &side(), WriteAction::Cancel, cancel, T0, &mut out);
    out.clear();
    telemetry.forget_sides_beyond(&account, &BTreeSet::new(), false, T0, &mut out);
    assert!(out.is_empty(), "an incomplete list proves nothing");
    telemetry.forget_sides_beyond(&account, &BTreeSet::new(), true, T0, &mut out);
    assert_eq!(
        lifecycle_events(&out),
        [(LifecycleEvent::StopGone, "hit".to_owned())]
    );
    out.clear();
    telemetry.forget_sides_beyond(&account, &BTreeSet::new(), true, T0, &mut out);
    assert!(out.is_empty(), "once");
}
