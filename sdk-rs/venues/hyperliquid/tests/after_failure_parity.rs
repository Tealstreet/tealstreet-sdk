//! Legacy TS response interceptors and updateOrder determine continuation.
mod support;
use safe_cex_engine::{Action, Command, Event, Notice, Outcome};
use serde_json::{Value, json};
use support::{advance_packet_timers, message, prepared_now, ready, reply};

fn amend_trace(
    protective: bool,
    cancel_error: Option<&str>,
    replacement_error: Option<&str>,
    expected: &[&str],
) {
    amend_trace_statuses(
        protective,
        cancel_error.map_or_else(|| json!("success"), |error| json!({"error":error})),
        replacement_error.map_or_else(
            || json!({"resting":{"oid":91}}),
            |error| json!({"error":error}),
        ),
        expected,
        false,
    );
}

fn amend_trace_statuses(
    protective: bool,
    cancel_status: Value,
    replacement_status: Value,
    expected: &[&str],
    unknown: bool,
) {
    let (failure, events, _) = amend_trace_failure(
        protective,
        cancel_status,
        replacement_status,
        expected,
        unknown,
    );
    if unknown {
        support::assert_unknown_publication(&failure.expect("failure"), &events, 77);
    }
}

/// The terminal failure (if any), the engine events and the engine after one
/// cancel-then-place amend.
fn amend_trace_failure(
    protective: bool,
    cancel_status: Value,
    replacement_status: Value,
    expected: &[&str],
    unknown: bool,
) -> (
    Option<Value>,
    Vec<safe_cex_engine::log::LogEvent>,
    safe_cex_engine::Engine<safe_cex_venue_hyperliquid::Hyperliquid>,
) {
    // A whole stop places its replacement first (`stop_move.rs`); a whole take profit does not.
    let source = if protective {
        json!({"coin":"BTC","oid":9,"side":"A","limitPx":"70","triggerPx":"120",
            "origSz":"0","sz":"0","reduceOnly":true,"children":[],"orderType":"Take Profit Market",
            "isTrigger":true,"isPositionTpsl":true,"cloid":"0x11111111111111111111111111111111"})
    } else {
        json!({"coin":"BTC","oid":9,"side":"B","limitPx":"100","origSz":"3","sz":"3",
            "reduceOnly":false,"children":[],"orderType":"Limit"})
    };
    let price = if protective { 125. } else { 110. };
    amend_source_trace_failure(
        source,
        price,
        cancel_status,
        replacement_status,
        expected,
        unknown,
    )
}

/// `amend_trace_failure` for any source order row, amended to `price`.
fn amend_source_trace_failure(
    source: Value,
    price: f64,
    cancel_status: Value,
    replacement_status: Value,
    expected: &[&str],
    unknown: bool,
) -> (
    Option<Value>,
    Vec<safe_cex_engine::log::LogEvent>,
    safe_cex_engine::Engine<safe_cex_venue_hyperliquid::Hyperliquid>,
) {
    let (mut engine, socket) = ready("disabled");
    message(
        &mut engine,
        socket,
        1500.,
        &json!({"channel":"orderUpdates","data":[{"order":source,"status":"open"}]}).to_string(),
    );
    prepared_now(&mut engine);
    engine.handle(
        2000.,
        Event::Command(Command::AmendOrder {
            command: 77,
            id: "9".into(),
            price: Some(price),
            amount: None,
        }),
    );
    let mut actions = prepared_now(&mut engine);
    let mut writes = Vec::new();
    let mut terminal = false;
    let mut failure = None;
    let mut events = Vec::new();
    for _ in 0..10 {
        for action in &actions {
            match action {
                Action::Http(request) if request.url.ends_with("/exchange") => {
                    let body: Value =
                        serde_json::from_str(request.body.as_deref().expect("body")).expect("wire");
                    let kind = match body["action"]["type"].as_str().expect("action type") {
                        "cancelByCloid" => "cancel",
                        kind => kind,
                    };
                    writes.push(kind.to_owned());
                    assert!(
                        writes.len() <= expected.len(),
                        "unexpected mutation after failure: {writes:?}"
                    );
                    let status = if kind == "cancel" {
                        cancel_status.clone()
                    } else {
                        replacement_status.clone()
                    };
                    // A top-level `status: "err"` reply is sent as the whole body.
                    let body = if status["status"] == "err" {
                        status
                    } else {
                        json!({"status":"ok","response":{"type":kind,"data":{"statuses":[status]}}})
                    };
                    reply(&mut engine, request, 200, &body.to_string());
                }
                Action::Http(request) if support::kind(request) == "orderStatus" => {
                    reply(
                        &mut engine,
                        request,
                        200,
                        &json!({"status":"order","order":{"order":source,"status":"open"}})
                            .to_string(),
                    );
                }
                Action::Notice(Notice::CommandFailed { command: 77, error }) => {
                    assert!(!terminal, "one terminal notice");
                    if unknown {
                        assert_eq!(error.outcome, Some(Outcome::Unknown));
                    }
                    failure = Some(serde_json::to_value(error).expect("error"));
                    terminal = true;
                }
                Action::Notice(Notice::CommandDone { command: 77, .. }) => {
                    assert!(!unknown, "uncertain write cannot report success");
                    assert!(!terminal, "one terminal notice");
                    terminal = true;
                }
                Action::Notice(Notice::Event(event)) => events.push(event.clone()),
                _ => {}
            }
        }
        let next = prepared_now(&mut engine);
        actions = advance_packet_timers(&mut engine, next, 20_000.);
    }
    assert_eq!(writes, expected);
    assert!(terminal, "one terminal notice");
    (failure, events, engine)
}

#[test]
fn terminal_cancel_miss_continues_to_replacement_as_ts() {
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: hyperliquid | cancel-replace/audit trading.rs:405
    // TS hyperliquid.exchange.ts:4227-4233,4411-4416 swallows this terminal state.
    amend_trace(
        false,
        Some("Order was never placed, already canceled, or filled. asset=0"),
        None,
        &["cancel", "order"],
    );
}

#[test]
fn ordinary_cancel_error_stops_before_replacement_as_ts() {
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: hyperliquid | cancel-replace/audit trading.rs:405
    // TS hyperliquid.api.ts:78-95 throws; hyperliquid.exchange.ts:4231-4232 rethrows.
    amend_trace(false, Some("Cannot cancel this order"), None, &["cancel"]);
}

#[test]
fn full_position_replacement_refusal_keeps_masters_one_shot_restore() {
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: hyperliquid | protective-compensation
    // TS hyperliquid.exchange.ts:4411-4416 has no catch/put-back after placement failure.
    // Protective put-back kept per Sam's decision, SPLIT_PLAN_INVARIANT.md exception 2.
    amend_trace(
        true,
        None,
        Some("Invalid TP/SL price."),
        &["cancel", "order", "order"],
    );
}

#[test]
fn ordinary_replacement_refusal_pins_cancel_then_failed_place_without_suffix() {
    // TS hyperliquid.exchange.ts:4411-4416 cancels before the rejected placement.
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: hyperliquid | cancel-replace/audit trading.rs:405
    amend_trace(
        false,
        None,
        Some("Order has invalid price."),
        &["cancel", "order"],
    );
}

#[test]
fn documented_replacement_refusal_is_declined_not_unknown() {
    // TEALSTREET-NEXT-EKA: a GTC amend with no reference price still cancels then places.
    // The replacement is a placement, so HL's documented place refusals apply to it.
    for refusal in [
        "Post only order would have immediately matched, bbo was 109.5. asset=0",
        "Insufficient margin to place order. asset=0",
        "Order price cannot be more than 80% away from the reference price asset=0",
    ] {
        let (failure, events, mut engine) = amend_trace_failure(
            false,
            json!("success"),
            json!({"error": refusal}),
            &["cancel", "order"],
            false,
        );
        let failure = failure.expect("terminal failure");
        assert!(
            !events.iter().any(|e| e.code == "order.outcome_unknown"),
            "a declined replacement is not an unknown outcome: {events:?}"
        );
        let message = failure["message"].as_str().expect("message");
        assert!(!message.contains(support::ENGINE_UNKNOWN_TEXT), "{failure}");
        assert!(
            message.contains(refusal.split(" asset=").next().unwrap()),
            "{failure}"
        );
        let elements = failure["elements"].as_array().expect("journal");
        assert_eq!(elements[0]["status"], "applied", "{failure}");
        assert_eq!(elements[1]["status"], "notSent", "{failure}");
        assert_eq!(failure["kind"], "rejected", "{failure}");
        assert_ne!(failure["outcome"], "unknown", "{failure}");
        // Nothing is unproven, so the symbol is not fenced: the next placement is sent.
        let order = serde_json::from_value(json!({
            "symbol":"BTC-PERP","type":"limit","side":"buy","price":100,"amount":1
        }))
        .expect("order");
        engine.handle(
            300_000.,
            Event::Command(Command::PlaceOrders {
                command: 78,
                orders: vec![order],
            }),
        );
        let next = prepared_now(&mut engine);
        let actions = advance_packet_timers(&mut engine, next, 320_000.);
        // A fenced placement fails before any write; this one is sent (and, unanswered, times out).
        let sent = actions.iter().position(|a| {
            matches!(a, Action::Http(r) if r.url.ends_with("/exchange")
                && serde_json::from_str::<Value>(r.body.as_deref().unwrap_or("{}"))
                    .is_ok_and(|b| b["action"]["type"] == "order"))
        });
        let refused = actions
            .iter()
            .position(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 78, .. })));
        assert!(
            sent.is_some_and(|sent| refused.is_none_or(|refused| sent < refused)),
            "the next placement is sent: {actions:?}"
        );
    }
}

#[test]
fn unknown_cancel_reply_keeps_fence_before_plain_or_protective_replacement() {
    // TS hyperliquid.exchange.ts:4221-4233,4411-4416 does not validate this 2xx cancel row.
    // PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at hyperliquid.exchange.ts:4221-4233,4411-4416.
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: hyperliquid | cancel-replace/audit trading.rs:405
    for protective in [false, true] {
        amend_trace_statuses(
            protective,
            json!({"mystery":true}),
            json!({"resting":{"oid":91}}),
            &["cancel"],
            true,
        );
    }
}

#[test]
fn unknown_replacement_reply_stops_without_retry_or_protective_put_back() {
    // TS hyperliquid.exchange.ts:2256-2279,4411-4416 throws, with no restoration path.
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: hyperliquid | protective-compensation
    for protective in [false, true] {
        amend_trace_statuses(
            protective,
            json!("success"),
            json!({"mystery":true}),
            &["cancel", "order"],
            true,
        );
    }
}

#[test]
fn terminal_cancel_miss_then_failed_replacement_never_says_cancelled() {
    // TEAL-58: HL's terminal-miss text cannot tell filled from cancelled, so neither
    // the wording nor the journal may claim a confirmed cancel. Routing is unchanged.
    let miss = "Order was never placed, already canceled, or filled. asset=0";
    for cancel in [
        json!({"error": miss}),
        json!({"status":"err","response": miss}),
    ] {
        let (failure, events, _) = amend_trace_failure(
            false,
            cancel,
            json!({"error":"Order has invalid price. asset=0"}),
            &["cancel", "order"],
            false,
        );
        let failure = failure.expect("terminal failure");
        let message = failure["message"].as_str().expect("message");
        assert!(
            message.contains(
                "Your BTC-PERP order was already closed (filled or cancelled) and its replacement was declined"
            ),
            "{failure}"
        );
        assert!(!message.contains("was cancelled"), "{failure}");
        assert_ne!(failure["outcome"], "unknown", "{failure}");
        assert!(!events.iter().any(|e| e.code == "order.outcome_unknown"));
        let cancel = &failure["elements"][0];
        assert_eq!(cancel["status"], "notSent", "{failure}");
        assert_eq!(cancel["error"]["outcome"], "rejected", "{failure}");
        assert_eq!(cancel["error"]["message"], miss, "{failure}");
    }
}

#[test]
fn terminal_cancel_miss_then_declined_sized_stop_replacement_never_says_removed() {
    // TEAL-58: on a stop this miss most likely means it triggered; never claim "removed".
    // Partly filled: an untouched one places the new stop first (TEAL-1158).
    let source = json!({"coin":"BTC","oid":9,"side":"A","limitPx":"70","triggerPx":"80",
        "origSz":"2","sz":"1","reduceOnly":true,"children":[],"orderType":"Stop Market",
        "isTrigger":true,"isPositionTpsl":false,"cloid":"0x11111111111111111111111111111111"});
    let (failure, _, _) = amend_source_trace_failure(
        source,
        75.,
        json!({"error":"Order was never placed, already canceled, or filled. asset=0"}),
        json!({"error":"Insufficient margin to place order. asset=0"}),
        &["cancel", "order"],
        false,
    );
    let failure = failure.expect("terminal failure");
    let message = failure["message"].as_str().expect("message");
    assert!(
        message.starts_with(
            "Your BTC-PERP stop was already closed (filled or cancelled) and its replacement was declined"
        ),
        "{failure}"
    );
    assert!(!message.contains("was removed"), "{failure}");
    assert_eq!(failure["elements"][0]["status"], "notSent", "{failure}");
}
