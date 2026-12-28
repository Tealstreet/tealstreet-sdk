//! Native modify preflight preserves resting orders before release; venue replies
//! still distinguish validation refusals from a replacement declined after cancellation.
mod support;
use safe_cex_engine::model::{OrderStatus, TimeInForce};
use safe_cex_engine::write_plan::ElementResult;
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Notice, Outcome, VenueError};
use safe_cex_venue_hyperliquid::Hyperliquid;
use serde_json::{Value, json};
use support::*;

const CLOID: &str = "0x00000000000000000000000000000001";
const BAND: &str = "Order price cannot be more than 80% away from the reference price";

fn resting(e: &mut Engine<Hyperliquid>, socket: safe_cex_engine::SocketId, row: Value) {
    if row["coin"] == "BTC" {
        quote(e, socket, "BTC", 1900., 99., 101.);
    }
    let frame = json!({"channel":"orderUpdates","data":[{"order":row,"status":"open"}]});
    message(e, socket, 1900.0, &frame.to_string());
    prepared_now(e);
}
fn limit(side: &str, price: &str, orig: &str, left: &str, tif: &str) -> Value {
    json!({"coin":"BTC","oid":9,"cloid":CLOID,"side":side,"limitPx":price,"origSz":orig,
        "sz":left,"reduceOnly":false,"orderType":"Limit","tif":tif})
}
fn amend(e: &mut Engine<Hyperliquid>, price: f64, amount: Option<f64>) {
    e.handle(
        2001.0,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: "9".into(),
            price: Some(price),
            amount,
        }),
    );
}
/// The first signed write, after the sizing read is answered from the stored row.
fn write(e: &mut Engine<Hyperliquid>) -> HttpRequest {
    for _ in 0..3 {
        let requests: Vec<_> = fire_timers(e)
            .into_iter()
            .filter_map(|a| match a {
                Action::Http(r) => Some(r),
                _ => None,
            })
            .collect();
        if let Some(r) = requests.iter().find(|r| r.url.ends_with("/exchange")) {
            return r.clone();
        }
        for r in requests.iter().filter(|r| kind(r) == "orderStatus") {
            answer_order_status(e, r);
        }
    }
    panic!("no write");
}
fn body(r: &HttpRequest) -> Value {
    serde_json::from_str(r.body.as_deref().unwrap()).unwrap()
}
fn statuses(rows: Value) -> String {
    json!({"status":"ok","response":{"type":"order","data":{"statuses":rows}}}).to_string()
}
fn action_write(actions: &[Action]) -> HttpRequest {
    actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => Some(r.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("one write: {actions:?}"))
}
fn exchange_writes(actions: &[Action]) -> usize {
    actions
        .iter()
        .filter(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
        .count()
}
fn done(actions: &[Action]) -> Option<Value> {
    actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandDone { command: 7, result }) => {
            Some(serde_json::from_str(result).unwrap())
        }
        _ => None,
    })
}
fn failed(actions: &[Action]) -> Option<VenueError> {
    actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { command: 7, error }) => Some(error.clone()),
        _ => None,
    })
}
fn order_status_read(actions: &[Action]) -> Option<HttpRequest> {
    actions.iter().find_map(|a| match a {
        Action::Http(r) if kind(r) == "orderStatus" => Some(r.clone()),
        _ => None,
    })
}
fn unknown_event(actions: &[Action]) -> bool {
    !safe_cex_engine::test_support::outcome_unknown_events(actions).is_empty()
}
fn assert_next_edit_is_not_fenced(e: &mut Engine<Hyperliquid>, socket: safe_cex_engine::SocketId) {
    let at = safe_cex_engine::test_support::dispatch_now(e) + 1.;
    quote(e, socket, "BTC", at, 99., 101.);
    e.handle_command(
        at,
        Command::AmendOrder {
            command: 8,
            id: "9".into(),
            price: Some(85.),
            amount: None,
        },
        Some(20_000),
    )
    .unwrap();
    let request = write(e);
    assert_eq!(body(&request)["action"]["type"], "batchModify");
}
// Follow only emitted readiness/pacing timers, never the live 20-second call timeout.
fn fire_timers(e: &mut Engine<Hyperliquid>) -> Vec<Action> {
    let actions = e.drain_plain().collect();
    let end = safe_cex_engine::test_support::dispatch_now(e) + 334.0;
    advance_packet_timers(e, actions, end)
}
fn rows(error: &VenueError) -> Vec<ElementResult> {
    error
        .elements
        .as_ref()
        .expect("journal rows")
        .0
        .iter()
        .map(|row| row.result.clone())
        .collect()
}
/// A resting buy below the mid, amended lower: nothing about it can execute.
fn boot_and_modify() -> (Engine<Hyperliquid>, HttpRequest) {
    let (e, _, request) = boot_and_modify_on_socket();
    (e, request)
}
fn boot_and_modify_on_socket() -> (Engine<Hyperliquid>, safe_cex_engine::SocketId, HttpRequest) {
    let (mut e, socket) = ready("disabled");
    resting(&mut e, socket, limit("B", "90", "1", "1", "Gtc"));
    amend(&mut e, 85.0, None);
    let request = write(&mut e);
    (e, socket, request)
}

#[test]
fn a_plain_limit_amend_is_one_batch_modify_and_adopts_the_new_oid() {
    let (mut e, socket, request) = boot_and_modify_on_socket();
    let action = &body(&request)["action"];
    assert_eq!(action["type"], "batchModify", "{action}");
    let modifies = action["modifies"].as_array().unwrap();
    assert_eq!(modifies.len(), 1);
    assert_eq!(modifies[0]["oid"], 9);
    let order = &modifies[0]["order"];
    assert_eq!(order["a"], 0);
    assert_eq!(order["b"], true);
    assert_eq!(order["p"], "85");
    assert_eq!(order["s"], "1");
    assert_eq!(order["r"], false);
    assert_eq!(order["t"]["limit"]["tif"], "Gtc");
    // The order keeps its own client ID, as a native amend does.
    assert_eq!(order["c"], CLOID);
    // always_place can place after a failed cancel, so it is never sent (and false is refused).
    assert!(action.get("a").is_none(), "{action}");
    assert!(action.get("builder").is_none(), "{action}");

    // HL always answers an accepted modify with a new oid and cancels the original.
    reply(
        &mut e,
        &request,
        200,
        &statuses(json!([{"resting":{"oid":12}}])),
    );
    let actions = prepared_now(&mut e);
    let result = done(&actions).expect("the modify settles the amend");
    assert_eq!(result["orderIds"], json!(["12"]));
    assert_eq!(result["clientOrderId"], CLOID);
    assert_eq!(exchange_writes(&actions), 0, "one write: {actions:?}");
    assert!(e.store().order("9").is_none(), "the original is retired");
    let moved = e.store().order("12").expect("the modified order");
    assert_eq!(moved.price, 85.0);
    assert_eq!(moved.status, OrderStatus::Open);
    assert_eq!(moved.client_order_id.as_deref(), Some(CLOID));
    // HL rests the modified order as ALO.
    assert_eq!(moved.time_in_force, Some(TimeInForce::PostOnly));
    // A late canceled frame for the original cannot drop the moved order's record or row.
    let frame = json!({"channel":"orderUpdates","data":[{"order":limit("B","90","1","1","Gtc"),"status":"canceled"}]});
    message(&mut e, socket, 2500.0, &frame.to_string());
    assert!(e.store().order("12").is_some());
}

#[test]
fn a_modify_whose_new_order_hl_refused_after_its_cancel_reports_the_lost_order() {
    let (mut e, request) = boot_and_modify();
    let refusal =
        "Error placing new order during modify: Order must have minimum value of $10. asset=0";
    reply(
        &mut e,
        &request,
        200,
        &statuses(json!([{ "error": refusal }])),
    );
    let actions = prepared_now(&mut e);
    let error = failed(&actions).expect("reported");
    // HL's words prove the cancel and a documented placement refusal: a known partial (F23).
    assert_eq!(error.outcome, None, "{error:?}");
    assert!(
        error
            .message
            .contains("Your BTC-PERP order was cancelled and its replacement was declined"),
        "{error:?}"
    );
    assert!(error.message.contains("minimum value of $10"), "{error:?}");
    assert!(!error.message.contains("asset="), "{error:?}");
    assert!(
        !error.message.contains("Error placing new order"),
        "{error:?}"
    );
    // The one row did what HL said: it cancelled the original and placed nothing.
    assert!(
        matches!(
            rows(&error).as_slice(),
            [ElementResult::Applied { effect: safe_cex_engine::write_plan::AppliedEffect::Cancel, target_order_id: Some(id), .. }] if id == "9"
        ),
        "{error:?}"
    );
    assert!(!unknown_event(&actions), "{actions:?}");
    assert_eq!(exchange_writes(&actions), 0, "never resent: {actions:?}");
    // HL cancelled it: the row is retired, and a lagging snapshot cannot bring it back.
    assert!(e.store().order("9").is_none(), "{:?}", e.store().order("9"));
    let lagging = json!([limit("B", "90", "1", "1", "Gtc")]).to_string();
    let actions = advance_packet_timers(&mut e, actions, 6000.0);
    let read = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if kind(r) == "frontendOpenOrders" => Some(r.clone()),
            _ => None,
        })
        .expect("the lost order schedules an order read");
    reply(&mut e, &read, 200, &lagging);
    prepared_now(&mut e);
    assert!(e.store().order("9").is_none(), "{:?}", e.store().order("9"));
    assert!(order_status_read(&actions).is_none(), "{actions:?}");
}

/// TEAL-1325: the distance refusal is documented like the others, and keeps HL's own number.
#[test]
fn a_modify_whose_new_order_was_too_far_away_is_a_known_loss() {
    let (mut e, request) = boot_and_modify();
    let refusal = "Error placing new order during modify: Order price cannot be more than 80% away from the reference price asset=0";
    reply(
        &mut e,
        &request,
        200,
        &statuses(json!([{ "error": refusal }])),
    );
    let actions = prepared_now(&mut e);
    let error = failed(&actions).expect("reported");
    assert_eq!(error.outcome, None, "{error:?}");
    assert!(
        error
            .message
            .contains("Your BTC-PERP order was cancelled and its replacement was declined"),
        "{error:?}"
    );
    assert!(error.message.contains("more than 80% away"), "{error:?}");
    assert!(!format!("{error:?}").contains("95%"), "{error:?}");
    assert!(!unknown_event(&actions), "{actions:?}");
    assert_eq!(exchange_writes(&actions), 0, "never resent: {actions:?}");
}

/// TEALSTREET-NEXT-F23: HL rests a modified order as ALO even when it was GTC, so a book
/// that crossed in flight refuses the new order after the cancel. HL's words prove both
/// halves, so it is a known partial like a declined cancel-replace, never Unknown or fenced.
#[test]
fn a_modify_whose_alo_placement_crossed_after_its_cancel_is_a_known_loss() {
    let (mut e, request) = boot_and_modify();
    let refusal = "Error placing new order during modify: Post only order would have immediately matched, bbo was 84.9@85. asset=0";
    reply(
        &mut e,
        &request,
        200,
        &statuses(json!([{ "error": refusal }])),
    );
    let actions = prepared_now(&mut e);
    let error = failed(&actions).expect("reported");
    assert_eq!(error.outcome, None, "{error:?}");
    assert!(
        error.message
            == "Your BTC-PERP order was cancelled but not replaced: Hyperliquid treats amended orders as post-only and the new price would have filled immediately. Place it again if you still want it.",
        "{error:?}"
    );
    // A loss, not a post-only refusal that left the order resting.
    assert!(
        !error
            .message
            .ends_with(safe_cex_engine::error::POST_ONLY_REFUSED),
        "{error:?}"
    );
    assert!(!unknown_event(&actions), "{actions:?}");
    assert_eq!(exchange_writes(&actions), 0, "never resent: {actions:?}");
    // The next order is sent, not held behind "An earlier order hasn’t been confirmed".
    let order: safe_cex_engine::model::PlaceOrderOpts = serde_json::from_value(json!({
        "symbol":"BTC-PERP","type":"limit","side":"buy","price":80,"amount":1
    }))
    .unwrap();
    e.handle(
        2002.0,
        Event::Command(Command::PlaceOrders {
            command: 8,
            orders: vec![order],
        }),
    );
    let actions = fire_timers(&mut e);
    assert!(failed(&actions).is_none(), "{actions:?}");
    assert_eq!(exchange_writes(&actions), 1, "{actions:?}");
}

/// Words HL does not document for a placement prove only the cancel: still Unknown.
#[test]
fn a_modify_lost_to_an_undocumented_placement_refusal_stays_unknown() {
    let (mut e, request) = boot_and_modify();
    let refusal = "Error placing new order during modify: Something new happened. asset=0";
    reply(
        &mut e,
        &request,
        200,
        &statuses(json!([{ "error": refusal }])),
    );
    let actions = prepared_now(&mut e);
    let error = failed(&actions).expect("reported");
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
    assert!(
        error
            .message
            .contains("Your BTC-PERP order was cancelled and its replacement was declined"),
        "{error:?}"
    );
}

/// TEALSTREET-NEXT-DZG: a cancel the stream reported while the sizing read was in flight
/// ends the order HL's slightly older read still called open. Nothing is sent, and the
/// refusal reads as the order having ended, like an unknown oid, so it reports as a warning.
#[test]
fn an_order_cancelled_while_its_amend_was_sizing_is_refused_as_ended() {
    let (mut e, socket) = ready("disabled");
    resting(&mut e, socket, limit("B", "90", "1", "1", "Gtc"));
    amend(&mut e, 85.0, None);
    let sizing = fire_timers(&mut e)
        .into_iter()
        .find_map(|a| match a {
            Action::Http(r) if kind(&r) == "orderStatus" => Some(r),
            _ => None,
        })
        .expect("sizing read");
    let cancelled = json!({"channel":"orderUpdates","data":[{"order":limit("B","90","1","1","Gtc"),"status":"canceled"}]});
    message(&mut e, socket, 2002.0, &cancelled.to_string());
    prepared_now(&mut e);
    assert!(e.store().order("9").is_none());
    let row = limit("B", "90", "1", "1", "Gtc");
    reply(
        &mut e,
        &sizing,
        200,
        &json!({"status":"order","order":{"order":row,"status":"open"}}).to_string(),
    );
    let actions = prepared_now(&mut e);
    let error = failed(&actions).expect("refused");
    assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
    assert_eq!(
        error.kind,
        Some(safe_cex_engine::ErrorKind::Rejected),
        "{error:?}"
    );
    assert_eq!(
        error.message,
        "Hyperliquid amendment not sent: the order is no longer open (it may have filled or been cancelled)",
        "{error:?}"
    );
    assert_eq!(exchange_writes(&actions), 0, "{actions:?}");
    assert!(!unknown_event(&actions), "{actions:?}");
}

#[test]
fn a_modify_refused_in_validation_leaves_the_order_unchanged() {
    for refusal in [
        "Price must be divisible by tick size. asset=0",
        "Cannot modify canceled or filled order",
    ] {
        let (mut e, request) = boot_and_modify();
        reply(
            &mut e,
            &request,
            200,
            &statuses(json!([{ "error": refusal }])),
        );
        let actions = prepared_now(&mut e);
        let error = failed(&actions).expect("refused");
        assert_eq!(error.outcome, Some(Outcome::Rejected), "{error:?}");
        // TEALSTREET-NEXT-ENQ: only the gone-order refusal is an expected one.
        assert_eq!(
            error.cause_code == Some(safe_cex_engine::error::ErrorCause::OrderGone),
            refusal.starts_with("Cannot modify"),
            "{error:?}"
        );
        assert!(
            error
                .message
                .starts_with("Your BTC-PERP order was not changed"),
            "{error:?}"
        );
        assert!(
            error
                .message
                .contains(refusal.split(" asset=").next().unwrap()),
            "{error:?}"
        );
        assert!(!error.message.contains("cancelled"), "{error:?}");
        assert!(
            matches!(rows(&error).as_slice(), [ElementResult::NotSent { .. }]),
            "{error:?}"
        );
        assert!(!unknown_event(&actions), "{actions:?}");
        assert_eq!(exchange_writes(&actions), 0, "never resent: {actions:?}");
        let order = e.store().order("9").expect("still resting");
        assert_eq!(order.price, 90.0);
        assert_eq!(order.status, OrderStatus::Open);
    }
}

#[test]
fn any_other_modify_refusal_is_unknown_and_never_resent() {
    for refusal in [
        BAND,
        "Insufficient margin to place order. asset=0",
        "Something new",
    ] {
        let (mut e, request) = boot_and_modify();
        reply(
            &mut e,
            &request,
            200,
            &statuses(json!([{ "error": refusal }])),
        );
        let actions = prepared_now(&mut e);
        let error = failed(&actions).expect("reported");
        assert_eq!(
            error.outcome,
            Some(Outcome::Unknown),
            "{refusal}: {error:?}"
        );
        assert_eq!(
            safe_cex_engine::test_support::named_cause(&error.message, ENGINE_UNKNOWN_TEXT),
            refusal.split(". asset").next().unwrap()
        );
        assert!(
            matches!(rows(&error).as_slice(), [ElementResult::Unknown { .. }]),
            "{error:?}"
        );
        assert!(unknown_event(&actions), "{actions:?}");
        assert_eq!(exchange_writes(&actions), 0, "never resent: {actions:?}");
        assert!(e.store().order("9").is_some(), "absence is never inferred");
    }
}

#[test]
fn an_unproven_modify_answer_is_unknown_and_never_resent() {
    for (status, answer) in [
        (
            200,
            r#"{"status":"ok","response":{"type":"default"}}"#.to_owned(),
        ),
        (200, statuses(json!([]))),
        (
            200,
            statuses(json!([{"resting":{"oid":9}},{"resting":{"oid":10}}])),
        ),
        (200, statuses(json!(["waitingForFill"]))),
        (200, statuses(json!([{"unexpected":{"oid":9}}]))),
        (200, "garbled".to_owned()),
        (
            500,
            r#"{"status":"err","response":"Internal error"}"#.to_owned(),
        ),
    ] {
        let (mut e, request) = boot_and_modify();
        reply(&mut e, &request, status, &answer);
        let actions = prepared_now(&mut e);
        let error = failed(&actions).unwrap_or_else(|| panic!("{answer}: {actions:?}"));
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{answer}: {error:?}");
        assert!(
            matches!(rows(&error).as_slice(), [ElementResult::Unknown { .. }]),
            "{answer}"
        );
        assert!(unknown_event(&actions), "{answer}: {actions:?}");
        assert_eq!(exchange_writes(&actions), 0, "{answer}: never resent");
        assert!(
            e.store().order("9").is_some(),
            "{answer}: absence is never inferred"
        );
    }
}

#[test]
fn a_top_level_refusal_of_the_modify_is_rejected_with_the_order_unchanged() {
    // `status: "err"` is HL refusing the whole action, so its cancel never ran.
    let (mut e, request) = boot_and_modify();
    reply(
        &mut e,
        &request,
        200,
        r#"{"status":"err","response":"User or API Wallet 0x1 does not exist."}"#,
    );
    let actions = prepared_now(&mut e);
    let error = failed(&actions).expect("refused");
    assert_eq!(error.outcome, Some(Outcome::Rejected), "{error:?}");
    assert!(
        error
            .message
            .starts_with("Your BTC-PERP order was not changed"),
        "{error:?}"
    );
    assert_eq!(exchange_writes(&actions), 0);
    assert_eq!(e.store().order("9").unwrap().price, 90.0);
}

/// The live capture (TEAL-29): the request shape we send, and HL's answers read as above.
#[test]
fn live_batch_modify_capture_matches_the_request_and_reads_each_answer() {
    let capture: Value =
        serde_json::from_str(include_str!("fixtures/hyperliquid-batch-modify.json")).unwrap();
    let cases = capture["cases"].as_object().unwrap();
    let (_, request) = boot_and_modify();
    let sent = &body(&request)["action"];
    let keys = |row: &Value| {
        let mut keys: Vec<_> = row.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    };
    // Every captured modify request, including the cloid sequence's.
    let mut captured: Vec<(String, &Value)> = Vec::new();
    for (name, case) in cases {
        match case["sequence"].as_array() {
            Some(steps) => captured.extend(
                steps
                    .iter()
                    .filter(|step| step["request"]["type"] == "batchModify")
                    .map(|step| (format!("{name}/{}", step["step"]), &step["request"])),
            ),
            None => captured.push((name.clone(), &case["modify"]["request"])),
        }
    }
    assert!(
        captured.len() > cases.len(),
        "the cloid sequence is included"
    );
    for (name, request) in captured {
        assert_eq!(request["type"], sent["type"], "{name}");
        assert_eq!(keys(request), keys(sent), "{name}");
        assert_eq!(
            keys(&request["modifies"][0]),
            keys(&sent["modifies"][0]),
            "{name}"
        );
        // Captures without a cloid omit `c`; we always send one.
        let mut order_keys = keys(&request["modifies"][0]["order"]);
        if !order_keys.contains(&"c".to_owned()) {
            order_keys.push("c".into());
            order_keys.sort();
        }
        assert_eq!(order_keys, keys(&sent["modifies"][0]["order"]), "{name}");
    }
    for (name, outcome) in [
        ("accepted_new_oid_original_cancelled", None),
        ("far_below_oracle_accepted", None),
        // A known partial: the cancel ran and HL named the placement refusal (F23).
        ("refused_min_value_cancels_original", Some(None)),
        ("refused_margin_cancels_original", Some(None)),
        ("min_value_uses_limit_price", None),
        (
            "refused_tick_size_keeps_original",
            Some(Some(Outcome::Rejected)),
        ),
        (
            "refused_unknown_oid_keeps_original",
            Some(Some(Outcome::Rejected)),
        ),
    ] {
        let (mut e, request) = boot_and_modify();
        let answer = cases[name]["modify"]["body"].to_string();
        reply(&mut e, &request, 200, &answer);
        let actions = prepared_now(&mut e);
        match outcome {
            None => assert!(done(&actions).is_some(), "{name}: {actions:?}"),
            Some(outcome) => {
                let error = failed(&actions).unwrap_or_else(|| panic!("{name}: {actions:?}"));
                assert_eq!(error.outcome, outcome, "{name}: {error:?}");
                // HL said whether the original survived: no unknown telemetry for either.
                assert!(!unknown_event(&actions), "{name}: {actions:?}");
                if name == "refused_margin_cancels_original" {
                    assert!(
                        error
                            .message
                            .contains("cancelled and its replacement was declined")
                            && error.message.contains("Insufficient margin"),
                        "{error:?}"
                    );
                }
            }
        }
        assert_eq!(exchange_writes(&actions), 0, "{name}");
    }
}

#[test]
fn a_partly_filled_limit_modifies_what_is_left() {
    let (mut e, socket) = ready("disabled");
    resting(&mut e, socket, limit("B", "90", "1", "0.6", "Gtc"));
    amend(&mut e, 85.0, None);
    let request = write(&mut e);
    assert_eq!(body(&request)["action"]["modifies"][0]["order"]["s"], "0.6");

    let (mut e, socket) = ready("disabled");
    resting(&mut e, socket, limit("B", "90", "1", "0.6", "Gtc"));
    amend(&mut e, 85.0, Some(2.0));
    let request = write(&mut e);
    // The caller's total, less the 0.4 already filled.
    assert_eq!(body(&request)["action"]["modifies"][0]["order"]["s"], "1.6");
}

#[test]
fn a_post_only_limit_keeps_alo_and_is_modified_on_the_passive_side() {
    let (mut e, socket) = ready("disabled");
    resting(&mut e, socket, limit("B", "90", "1", "1", "Alo"));
    assert_eq!(
        e.store().order("9").unwrap().time_in_force,
        Some(TimeInForce::PostOnly)
    );
    amend(&mut e, 85.0, None);
    let request = write(&mut e);
    let action = &body(&request)["action"];
    assert_eq!(action["type"], "batchModify", "{action}");
    assert_eq!(action["modifies"][0]["order"]["t"]["limit"]["tif"], "Alo");
}

#[test]
fn an_alo_order_of_unknown_intent_is_never_moved_through_the_mid() {
    // After a reload an ALO row may be post-only or a GTC that HL rested as ALO. A crossing
    // ALO modify loses it, and switching it to GTC could fill a genuine post-only order.
    for (side, from, to) in [("B", "90", 105.0), ("A", "110", 95.0)] {
        let (mut e, socket) = ready("disabled");
        resting(&mut e, socket, limit(side, from, "1", "1", "Alo"));
        amend(&mut e, to, None);
        let mut actions = prepared_now(&mut e);
        actions.extend(fire_timers(&mut e));
        assert_eq!(exchange_writes(&actions), 0, "{side}: {actions:?}");
        let error = failed(&actions).unwrap_or_else(|| panic!("{side}: {actions:?}"));
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
        assert!(
            error
                .message
                .starts_with("Your BTC-PERP order was not changed")
                && error.message.contains("post-only"),
            "{error:?}"
        );
        let order = e.store().order("9").unwrap();
        assert_eq!(order.price.to_string(), from, "{side}");
        assert_eq!(order.status, OrderStatus::Open);
    }
}

#[test]
fn a_post_only_modify_whose_price_crossed_while_it_waited_is_not_sent() {
    let (mut e, socket) = ready("disabled");
    resting(&mut e, socket, limit("B", "90", "1", "1", "Alo"));
    amend(&mut e, 85.0, None);
    let issued = prepared_now(&mut e);
    let read = order_status_read(&issued).expect("sizing precedes the modify");
    message(
        &mut e,
        socket,
        2002.0,
        r#"{"channel":"allMids","data":{"mids":{"BTC":"80"}}}"#,
    );
    answer_order_status(&mut e, &read);
    let actions = fire_timers(&mut e);
    assert_eq!(exchange_writes(&actions), 0, "{actions:?}");
    let error = failed(&actions).expect("refused");
    assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
    assert!(error.message.contains("post-only"), "{error:?}");
    assert_eq!(e.store().order("9").unwrap().price, 90.0);
}

#[test]
fn a_gtc_limit_moved_to_where_it_may_execute_keeps_cancel_then_replace() {
    // HL refuses a modify to an executable GTC price; a fill is what the caller asked for.
    for (side, from, to) in [("B", "90", 105.0), ("A", "110", 95.0)] {
        let (mut e, socket) = ready("disabled");
        resting(&mut e, socket, limit(side, from, "1", "1", "Gtc"));
        amend(&mut e, to, None);
        let request = write(&mut e);
        assert_eq!(body(&request)["action"]["type"], "cancel", "{side} {to}");
    }
}

#[test]
fn stop_and_take_profit_amends_keep_guarded_cancel_then_replace() {
    let (mut e, socket) = ready("disabled");
    let row = json!({"coin":"BTC","oid":9,"cloid":CLOID,"side":"A","limitPx":"80","origSz":"1",
        "sz":"1","reduceOnly":true,"orderType":"Stop Market","triggerPx":"80","isTrigger":true});
    resting(&mut e, socket, row);
    amend(&mut e, 75.0, None);
    let request = write(&mut e);
    assert_eq!(body(&request)["action"]["type"], "cancel");
}

#[test]
fn a_modify_prepared_before_the_amend_deadline_cannot_claim_after_it() {
    use safe_cex_engine::request_context::{HttpAction, Prepared};
    for claim_at in [2001.0 + 5000.0, 2001.0 + 5001.0] {
        let (mut e, socket) = ready("disabled");
        resting(&mut e, socket, limit("B", "90", "1", "1", "Gtc"));
        amend(&mut e, 85.0, None);
        let issued = prepared_now(&mut e);
        let read = order_status_read(&issued).expect("sizing precedes the modify");
        answer_order_status(&mut e, &read);
        let (preparation, request) = e
            .drain_actions()
            .find_map(|a| match a {
                Action::ManagedHttp(a) => match *a {
                    HttpAction::Prepare {
                        preparation,
                        request,
                        ..
                    } if request.url.ends_with("/exchange") => Some((preparation, request)),
                    _ => None,
                },
                _ => None,
            })
            .expect("the modify owns a prepared route before the deadline");
        e.http_prepared(
            2001.0,
            preparation,
            Prepared {
                id: request.id.0,
                expires_at: None,
            },
        );
        let permit = e
            .drain_actions()
            .find_map(|a| match a {
                Action::ManagedHttp(a) => match *a {
                    HttpAction::Bind { permit, .. } => Some(permit),
                    _ => None,
                },
                _ => None,
            })
            .expect("signed modify bound before the deadline");
        assert!(
            e.claim_http(claim_at, permit).is_err(),
            "an expired modify must never be released"
        );
        let actions = prepared_now(&mut e);
        assert_eq!(exchange_writes(&actions), 0, "{actions:?}");
        let error = failed(&actions).expect("refused");
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
        assert_eq!(e.store().order("9").unwrap().price, 90.0);
    }
}

#[test]
fn a_modify_of_an_order_hl_says_already_ended_reconciles_the_row() {
    let (mut e, request) = boot_and_modify();
    reply(
        &mut e,
        &request,
        200,
        &statuses(json!([{ "error": "Cannot modify canceled or filled order" }])),
    );
    let actions = prepared_now(&mut e);
    assert_eq!(failed(&actions).unwrap().outcome, Some(Outcome::Rejected));
    // It ended (filled or cancelled): an order read settles the row instead of leaving it Open.
    let actions = advance_packet_timers(&mut e, actions, 6000.0);
    let read = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if kind(r) == "frontendOpenOrders" => Some(r.clone()),
            _ => None,
        })
        .expect("an order read reconciles the ended order");
    reply(&mut e, &read, 200, "[]");
    prepared_now(&mut e);
    assert!(e.store().order("9").is_none(), "{:?}", e.store().order("9"));
}

#[test]
fn a_modify_whose_price_became_executable_while_it_waited_is_not_sent() {
    let (mut e, socket) = ready("disabled");
    resting(&mut e, socket, limit("B", "90", "1", "1", "Gtc"));
    amend(&mut e, 85.0, None);
    let issued = prepared_now(&mut e);
    let read = order_status_read(&issued).expect("sizing precedes the modify");
    // The mid falls through the new price while the sizing read is out.
    message(
        &mut e,
        socket,
        2002.0,
        r#"{"channel":"allMids","data":{"mids":{"BTC":"80"}}}"#,
    );
    answer_order_status(&mut e, &read);
    let actions = fire_timers(&mut e);
    assert_eq!(exchange_writes(&actions), 0, "{actions:?}");
    let error = failed(&actions).expect("refused");
    assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
    assert!(
        error
            .message
            .starts_with("Your BTC-PERP order was not changed"),
        "{error:?}"
    );
    let order = e.store().order("9").unwrap();
    assert_eq!((order.price, order.status), (90.0, OrderStatus::Open));
}

/// Accepts the passive modify of order 9 to 85 as new oid 12, on its own socket.
fn modified_to_12() -> (Engine<Hyperliquid>, safe_cex_engine::SocketId) {
    let (mut e, socket, request) = boot_and_modify_on_socket();
    reply(
        &mut e,
        &request,
        200,
        &statuses(json!([{"resting":{"oid":12,"cloid":CLOID}}])),
    );
    done(&prepared_now(&mut e)).expect("accepted");
    (e, socket)
}

#[test]
fn a_second_amend_through_the_mid_after_a_modify_still_cancels_and_replaces_as_gtc() {
    // HL rests the modified order as ALO; the caller's GTC must still decide the next amend.
    let (mut e, _) = modified_to_12();
    assert_eq!(
        e.store().order("12").unwrap().time_in_force,
        Some(TimeInForce::PostOnly)
    );
    e.handle(
        3000.0,
        Event::Command(Command::AmendOrder {
            command: 8,
            id: "12".into(),
            price: Some(105.0),
            amount: None,
        }),
    );
    let cancel = write(&mut e);
    assert_eq!(
        body(&cancel)["action"]["type"],
        "cancel",
        "never an ALO modify that crosses"
    );
    reply(
        &mut e,
        &cancel,
        200,
        r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#,
    );
    let place = write(&mut e);
    let wire = &body(&place)["action"]["orders"][0];
    assert_eq!(wire["t"]["limit"]["tif"], "Gtc", "{wire}");
    assert_eq!(wire["p"], "105");
    // A separate order never reuses the cloid; only a modify carries it.
    assert_ne!(wire["c"], CLOID);
}

#[test]
fn a_refused_modify_leaves_the_order_record_as_it_was() {
    let (mut e, socket, request) = boot_and_modify_on_socket();
    reply(
        &mut e,
        &request,
        200,
        &statuses(json!([{ "error": "Price must be divisible by tick size. asset=0" }])),
    );
    failed(&prepared_now(&mut e)).expect("refused");
    // A later frame for the unchanged original that omits its type must not adopt the
    // refused modify's price or ALO.
    let frame = json!({"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":9,
        "cloid":CLOID,"side":"B","limitPx":"90","origSz":"1","sz":"1"},"status":"open"}]});
    message(&mut e, socket, 2600.0, &frame.to_string());
    prepared_now(&mut e);
    let order = e.store().order("9").unwrap();
    assert_eq!(order.price, 90.0);
    assert_ne!(order.time_in_force, Some(TimeInForce::PostOnly));
}

#[test]
fn a_stale_frame_for_the_modified_original_cannot_restore_it() {
    let (mut e, socket) = modified_to_12();
    resting(&mut e, socket, limit("B", "90", "1", "1", "Gtc"));
    assert!(e.store().order("9").is_none());
    assert!(e.store().order("12").is_some());
}

#[test]
fn the_moved_order_keeps_its_recorded_reduce_only_through_a_sparse_frame() {
    let (mut e, socket) = ready("disabled");
    let mut row = limit("A", "110", "1", "1", "Gtc");
    row["reduceOnly"] = json!(true);
    resting(&mut e, socket, row);
    amend(&mut e, 115.0, None);
    let request = write(&mut e);
    assert_eq!(body(&request)["action"]["modifies"][0]["order"]["r"], true);
    reply(
        &mut e,
        &request,
        200,
        &statuses(json!([{"resting":{"oid":12,"cloid":CLOID}}])),
    );
    done(&prepared_now(&mut e)).expect("accepted");
    let cancelled = json!({"channel":"orderUpdates","data":[{"order":limit("A","110","1","1","Gtc"),"status":"canceled"}]});
    message(&mut e, socket, 2600.0, &cancelled.to_string());
    let sparse = json!({"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":12,
        "cloid":CLOID,"side":"A","limitPx":"115","origSz":"1","sz":"1"},"status":"open"}]});
    message(&mut e, socket, 2700.0, &sparse.to_string());
    prepared_now(&mut e);
    let order = e.store().order("12").expect("the moved order");
    assert!(order.reduce_only, "{order:?}");
    assert_eq!(order.price, 115.0);
}

#[test]
fn a_modify_answered_filled_never_leaves_an_open_row() {
    let (mut e, request) = boot_and_modify();
    reply(
        &mut e,
        &request,
        200,
        &statuses(json!([{"filled":{"totalSz":"1","avgPx":"85","oid":12}}])),
    );
    let actions = prepared_now(&mut e);
    let result = done(&actions).expect("settled");
    assert_eq!(result["orderIds"], json!(["12"]));
    assert!(e.store().order("9").is_none());
    assert!(
        e.store().order("12").is_none(),
        "{:?}",
        e.store().order("12")
    );
    let actions = advance_packet_timers(&mut e, actions, 6000.0);
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if kind(r) == "clearinghouseState")),
        "the fill refreshes the position: {actions:?}"
    );
}

#[test]
fn a_caller_client_id_already_on_an_open_order_is_refused_before_any_write() {
    let (mut e, socket) = ready("disabled");
    resting(&mut e, socket, limit("B", "90", "1", "1", "Gtc"));
    let order: safe_cex_engine::model::PlaceOrderOpts = serde_json::from_value(json!({
        "symbol":"BTC-PERP","type":"limit","side":"buy","price":80,"amount":1,"clientOrderId":CLOID
    }))
    .unwrap();
    e.handle(
        2001.0,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: vec![order],
        }),
    );
    let actions = fire_timers(&mut e);
    let error = failed(&actions).expect("refused");
    assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
    assert_eq!(exchange_writes(&actions), 0);
}

#[test]
fn a_cancel_and_replace_amend_never_reuses_the_cloid() {
    let (mut e, socket) = ready("disabled");
    resting(&mut e, socket, limit("B", "90", "1", "1", "Gtc"));
    amend(&mut e, 105.0, None);
    let cancel = write(&mut e);
    reply(
        &mut e,
        &cancel,
        200,
        r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#,
    );
    let place = write(&mut e);
    assert_ne!(body(&place)["action"]["orders"][0]["c"], CLOID);
}

#[test]
fn a_modify_of_an_order_without_a_client_id_never_invents_one() {
    // An order placed elsewhere without a cloid; HL lists it with none.
    let (mut e, socket) = ready("disabled");
    let mut row = limit("B", "90", "1", "1", "Gtc");
    row.as_object_mut().unwrap().remove("cloid");
    resting(&mut e, socket, row);
    assert_eq!(e.store().order("9").unwrap().client_order_id, None);
    amend(&mut e, 85.0, None);
    let request = write(&mut e);
    let action = &body(&request)["action"];
    assert_eq!(action["type"], "batchModify", "{action}");
    assert!(
        action["modifies"][0]["order"].get("c").is_none(),
        "{action}"
    );
    reply(
        &mut e,
        &request,
        200,
        &statuses(json!([{"resting":{"oid":12}}])),
    );
    let result = done(&prepared_now(&mut e)).expect("accepted");
    // With no client ID the result is the bare id list.
    assert_eq!(result, json!(["12"]));
    assert_eq!(e.store().order("12").unwrap().client_order_id, None);
}

#[test]
fn a_client_id_lookup_after_a_modify_names_the_live_successor_without_an_order_status_read() {
    // HL answers orderStatus(cloid) with the CANCELLED original after a modify (live,
    // TEAL-29), so the lookup must come from the held successor, never from that read.
    let (mut e, _) = modified_to_12();
    e.handle_command(
        5000.,
        Command::Query {
            command: 9,
            query: safe_cex_engine::Query::OrderByClientId {
                symbol: "BTC-PERP".into(),
                client_order_id: CLOID.into(),
            },
        },
        Some(safe_cex_engine::MAX_COMMAND_WAIT_MS),
    )
    .unwrap();
    let actions = prepared_now(&mut e);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if kind(r) == "orderStatus")),
        "{actions:?}"
    );
    let result = actions
        .into_iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandDone { command: 9, result }) => {
                Some(serde_json::from_str::<Value>(&result).unwrap())
            }
            _ => None,
        })
        .expect("answered");
    assert_eq!(result["found"], true);
    assert_eq!(result["order"]["id"], "12", "{result}");
    assert_eq!(result["order"]["status"], "open", "{result}");
}

/// The live cloid capture (TEAL-29): the refused and accepted answers HL sent with a cloid.
#[test]
fn live_cloid_capture_keeps_the_cloid_on_the_new_oid() {
    let capture: Value =
        serde_json::from_str(include_str!("fixtures/hyperliquid-batch-modify.json")).unwrap();
    let steps = capture["cases"]["cloid_reused_through_modify"]["sequence"]
        .as_array()
        .unwrap();
    let step = |name: &str| {
        steps
            .iter()
            .find(|s| s["step"] == name)
            .unwrap_or_else(|| panic!("{name}"))
    };
    let modify = step("modify-accepted");
    let sent = &modify["request"]["modifies"][0]["order"]["c"];
    let kept = &modify["body"]["response"]["data"]["statuses"][0]["resting"]["cloid"];
    assert_eq!(sent, kept, "HL keeps the cloid on the new oid");

    let (mut e, request) = boot_and_modify();
    reply(
        &mut e,
        &request,
        200,
        &step("modify-tick")["body"].to_string(),
    );
    let error = failed(&prepared_now(&mut e)).expect("tick refusal");
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert_eq!(e.store().order("9").unwrap().price, 90.0);

    let (mut e, request) = boot_and_modify();
    reply(&mut e, &request, 200, &modify["body"].to_string());
    let result = done(&prepared_now(&mut e)).expect("accepted");
    let new_oid = modify["body"]["response"]["data"]["statuses"][0]["resting"]["oid"].to_string();
    assert_eq!(result["orderIds"], json!([new_oid]));
    assert!(e.store().order("9").is_none());
    assert_eq!(
        e.store()
            .order(&new_oid)
            .unwrap()
            .client_order_id
            .as_deref(),
        Some(CLOID)
    );
}

#[test]
fn an_unlisted_top_level_refusal_of_the_modify_stays_unknown() {
    // Undocumented HL text proves nothing, as for every Hyperliquid write.
    let (mut e, request) = boot_and_modify();
    reply(
        &mut e,
        &request,
        200,
        r#"{"status":"err","response":"Something new"}"#,
    );
    let actions = prepared_now(&mut e);
    let error = failed(&actions).expect("reported");
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
    assert!(!error.message.contains("not changed"), "{error:?}");
    assert_eq!(exchange_writes(&actions), 0);
}

/// TEAL-246: HL values a replacement at the price it receives, so the $10 check uses the wire price.
#[test]
fn an_amend_worth_under_ten_dollars_at_the_sent_price_is_not_sent() {
    let (mut e, socket) = ready("disabled");
    resting(&mut e, socket, limit("B", "90", "1", "1", "Gtc"));
    // 0.11 at 90.94 is $10.0034, but BTC prices carry one decimal: HL gets 90.9, $9.999.
    amend(&mut e, 90.94, Some(0.11));
    let actions = fire_timers(&mut e);
    let read = order_status_read(&actions).expect("the sizing read");
    answer_order_status(&mut e, &read);
    let mut actions = prepared_now(&mut e);
    actions.extend(fire_timers(&mut e));
    let error = failed(&actions).expect("refused before any write");
    assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
    assert!(error.message.contains("worth under $10"), "{error:?}");
    assert_eq!(exchange_writes(&actions), 0, "{actions:?}");
    assert_eq!(e.store().order("9").unwrap().price, 90.0);

    // At a price that stays $10 once sent, the same amend is one modify.
    let (mut e, socket) = ready("disabled");
    resting(&mut e, socket, limit("B", "90", "1", "1", "Gtc"));
    amend(&mut e, 91.0, Some(0.11));
    let request = write(&mut e);
    assert_eq!(body(&request)["action"]["modifies"][0]["order"]["p"], "91");
}

/// HL values an order at its limit price, not the mark (live, `min_value_uses_limit_price`):
/// a sell above the mark worth $10 there is modified, one under $10 there is not sent.
#[test]
fn a_sell_above_the_mark_is_valued_at_its_limit_price() {
    for (amount, sent) in [(0.09, true), (0.08, false)] {
        let (mut e, socket) = ready("disabled");
        resting(&mut e, socket, limit("A", "110", "1", "1", "Gtc"));
        // At 120 the mark (100) values both under $10; the limit price values 0.09 at $10.80.
        amend(&mut e, 120.0, Some(amount));
        let actions = fire_timers(&mut e);
        let read = order_status_read(&actions).expect("the sizing read");
        answer_order_status(&mut e, &read);
        let mut actions = prepared_now(&mut e);
        actions.extend(fire_timers(&mut e));
        let modify = actions.iter().any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange") && body(r)["action"]["type"] == "batchModify"));
        assert_eq!(modify, sent, "{amount}: {actions:?}");
        if !sent {
            let error = failed(&actions).expect("refused");
            assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
        }
    }
}

#[test]
fn sparse_stream_cannot_remove_reduce_only_on_amend() {
    for sparse in [false, true] {
        let (mut e, socket) = ready("disabled");
        let mut protected = limit("B", "90", "1", "1", "Gtc");
        protected["reduceOnly"] = true.into();
        protected["children"] = json!([]);
        resting(&mut e, socket, protected.clone());
        if sparse {
            let row = json!({"coin":"BTC","oid":9,"cloid":CLOID,"side":"B","limitPx":"90","origSz":"1","sz":"1","timestamp":1901});
            resting(&mut e, socket, row);
        }
        amend(&mut e, 85.0, None);
        let issued = fire_timers(&mut e);
        let read = order_status_read(&issued).expect("fresh sizing read");
        let reply_body =
            json!({"status":"order","order":{"order":protected,"status":"open"}}).to_string();
        reply(&mut e, &read, 200, &reply_body);
        let sent = write(&mut e);
        assert_eq!(
            body(&sent)["action"]["modifies"][0]["order"]["r"],
            true,
            "sparse={sparse}"
        );
    }
}

fn fresh_reduce_only_while_inspecting_is_retained(price: f64) {
    let (mut e, socket) = ready("disabled");
    let initial = limit("B", "90", "1", "1", "Gtc");
    resting(&mut e, socket, initial.clone());
    assert!(!e.store().order("9").unwrap().reduce_only);
    amend(&mut e, price, None);
    let issued = fire_timers(&mut e);
    assert_eq!(exchange_writes(&issued), 0);
    let inspect = order_status_read(&issued).expect("fresh source read remains pending");

    let mut current = initial;
    current["reduceOnly"] = true.into();
    current["children"] = json!([]);
    let at = safe_cex_engine::test_support::dispatch_now(&e) + 1.0;
    message(
        &mut e,
        socket,
        at,
        &json!({"channel":"orderUpdates","data":[{
            "order":current,"status":"open"
        }]})
        .to_string(),
    );
    assert!(
        e.store().order("9").unwrap().reduce_only,
        "complete WS row changed the source before its inspect response"
    );
    let output = prepared_now(&mut e);
    assert_eq!(exchange_writes(&output), 0);
    reply(
        &mut e,
        &inspect,
        200,
        &json!({"status":"order","order":{
            "order":current,"status":"open"
        }})
        .to_string(),
    );
    let mut output = prepared_now(&mut e);
    output.extend(fire_timers(&mut e));
    let mutation = output.iter().find_map(|action| match action {
        Action::Http(request) if request.url.ends_with("/exchange") => Some(request.clone()),
        _ => None,
    });
    let Some(mutation) = mutation else {
        let error = failed(&output)
            .expect("a changed source must preserve protection or visibly refuse before writing");
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
        assert_eq!(e.store().order("9").unwrap().status, OrderStatus::Open);
        return;
    };
    let action = body(&mutation)["action"].clone();
    if price < 100.0 {
        assert_eq!(action["type"], "batchModify");
        assert_eq!(
            action["modifies"][0]["order"]["r"], true,
            "fresh WS/REST reduce-only must replace the command's older false flag: {action}"
        );
    } else {
        assert_eq!(action["type"], "cancel");
        reply(
            &mut e,
            &mutation,
            200,
            r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#,
        );
        let replacement = write(&mut e);
        let action = body(&replacement)["action"].clone();
        assert_eq!(action["type"], "order");
        assert_eq!(
            action["orders"][0]["r"], true,
            "the captured replacement must preserve freshly reconciled reduce-only: {action}"
        );
    }
}

#[test]
fn sparse_same_cloid_update_retains_explicit_reduce_only_after_modify() {
    let (mut e, socket, request) = boot_and_modify_on_socket();
    reply(
        &mut e,
        &request,
        200,
        &statuses(json!([{"resting":{"oid":12}}])),
    );
    prepared_now(&mut e);
    assert!(!e.store().order("12").unwrap().reduce_only);
    let mut current = limit("B", "85", "1", "1", "Alo");
    current["oid"] = 12.into();
    current["reduceOnly"] = true.into();
    current["children"] = json!([]);
    let at = safe_cex_engine::test_support::dispatch_now(&e) + 1.0;
    message(
        &mut e,
        socket,
        at,
        &json!({"channel":"orderUpdates","data":[{
            "order":current,"status":"open"
        }]})
        .to_string(),
    );
    prepared_now(&mut e);
    assert!(e.store().order("12").unwrap().reduce_only);
    current.as_object_mut().unwrap().remove("reduceOnly");
    message(
        &mut e,
        socket,
        at + 1.0,
        &json!({"channel":"orderUpdates","data":[{
            "order":current,"status":"open"
        }]})
        .to_string(),
    );
    prepared_now(&mut e);
    assert!(
        e.store().order("12").unwrap().reduce_only,
        "a sparse update must retain observed reduce-only over stale same-cloid placement metadata"
    );
}

#[test]
fn fresh_reduce_only_after_inspection_starts_is_retained_by_passive_modify() {
    fresh_reduce_only_while_inspecting_is_retained(85.0);
}

#[test]
fn fresh_reduce_only_after_inspection_starts_is_retained_by_crossing_replacement() {
    fresh_reduce_only_while_inspecting_is_retained(105.0);
}

#[test]
fn reduce_only_changed_after_binding_refuses_before_the_first_write() {
    use safe_cex_engine::request_context::{HttpAction, Prepared};
    for price in [85.0, 105.0] {
        let (mut e, socket) = ready("disabled");
        let initial = limit("B", "90", "1", "1", "Gtc");
        resting(&mut e, socket, initial.clone());
        amend(&mut e, price, None);
        let issued = prepared_now(&mut e);
        let inspect = order_status_read(&issued).expect("sizing precedes the first write");
        answer_order_status(&mut e, &inspect);
        let (preparation, request) = e
            .drain_actions()
            .find_map(|action| match action {
                Action::ManagedHttp(action) => match *action {
                    HttpAction::Prepare {
                        preparation,
                        request,
                        ..
                    } if request.url.ends_with("/exchange") => Some((preparation, request)),
                    _ => None,
                },
                _ => None,
            })
            .expect("first modify or cancel prepared with reconciled reduce-only false");
        let at = safe_cex_engine::test_support::dispatch_now(&e);
        e.http_prepared(
            at,
            preparation,
            Prepared {
                id: request.id.0,
                expires_at: None,
            },
        );
        let (permit, bound) = e
            .drain_actions()
            .find_map(|action| match action {
                Action::ManagedHttp(action) => match *action {
                    HttpAction::Bind {
                        permit, request, ..
                    } => Some((permit, request)),
                    _ => None,
                },
                _ => None,
            })
            .expect("signed first mutation is bound but unclaimed");
        assert_eq!(
            body(&bound)["action"]["type"],
            if price < 100.0 {
                "batchModify"
            } else {
                "cancel"
            }
        );
        let mut updated = initial;
        updated["reduceOnly"] = true.into();
        updated["children"] = json!([]);
        message(
            &mut e,
            socket,
            at + 1.0,
            &json!({"channel":"orderUpdates","data":[{
                "order":updated,"status":"open"
            }]})
            .to_string(),
        );
        assert!(e.store().order("9").unwrap().reduce_only);
        updated.as_object_mut().unwrap().remove("reduceOnly");
        message(
            &mut e,
            socket,
            at + 2.0,
            &json!({"channel":"orderUpdates","data":[{
                "order":updated,"status":"open"
            }]})
            .to_string(),
        );
        assert!(
            e.claim_http(at + 2.0, permit).is_err(),
            "price={price}: changed reduce-only must fence the first destructive Claim"
        );
        let output = prepared_now(&mut e);
        assert_eq!(exchange_writes(&output), 0, "{output:?}");
        let error = failed(&output).expect("changed protection is visibly refused");
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
        assert!(error.message.contains("reduce-only"), "{error:?}");
        let source = e.store().order("9").expect("source remains open");
        assert_eq!(source.status, OrderStatus::Open);
        assert_eq!(source.price, 90.0);
        assert!(source.reduce_only);
    }
}

#[test]
fn fresh_rest_protection_metadata_fences_sparse_stream_amends() {
    for field in ["children", "reduceOnly", "orderType"] {
        let (mut e, socket) = ready("disabled");
        let initial = limit("B", "90", "1", "1", "Gtc");
        resting(&mut e, socket, initial.clone());
        amend(&mut e, 85.0, None);
        let issued = fire_timers(&mut e);
        let read = order_status_read(&issued).expect("fresh sizing read");
        let mut source = initial;
        source["children"] = json!([]);
        match field {
            "children" => {
                source["children"] = json!([{"oid":10,"orderType":"Stop Market","triggerPx":"80"}])
            }
            "reduceOnly" => source["reduceOnly"] = true.into(),
            "orderType" => {
                source["orderType"] = "Stop Market".into();
                source["triggerPx"] = "80".into();
            }
            _ => unreachable!(),
        }
        reply(
            &mut e,
            &read,
            200,
            &json!({"status":"order","order":{"order":source,"status":"open"}}).to_string(),
        );
        let output = fire_timers(&mut e);
        if field == "children" {
            // HL's modify carries an unfilled entry's children to its new oid (live 2026-12-09).
            assert_eq!(exchange_writes(&output), 1, "{output:?}");
            continue;
        }
        assert_eq!(
            exchange_writes(&output),
            0,
            "{field}: protection must not be replaced from the sparse row"
        );
        assert!(failed(&output).is_some());
        assert_eq!(e.store().order("9").unwrap().status, OrderStatus::Open);
    }
}

#[test]
fn incomplete_rest_protection_evidence_refuses_before_write() {
    for field in ["children", "reduceOnly", "orderType"] {
        let (mut e, socket) = ready("disabled");
        let initial = limit("B", "90", "1", "1", "Gtc");
        resting(&mut e, socket, initial.clone());
        amend(&mut e, 85.0, None);
        let issued = fire_timers(&mut e);
        let read = order_status_read(&issued).unwrap();
        let mut source = initial;
        source["children"] = json!([]);
        source.as_object_mut().unwrap().remove(field);
        reply(
            &mut e,
            &read,
            200,
            &json!({"status":"order","order":{"order":source,"status":"open"}}).to_string(),
        );
        let output = fire_timers(&mut e);
        assert_eq!(exchange_writes(&output), 0, "{field}");
        assert!(failed(&output).is_some());
    }
}

#[test]
fn late_attached_children_veto_a_prepared_modify_at_final_claim() {
    use safe_cex_engine::request_context::{HttpAction, Prepared};
    for linked_id in [9, 10] {
        let (mut e, socket) = ready("disabled");
        resting(&mut e, socket, limit("B", "90", "1", "1", "Gtc"));
        amend(&mut e, 85.0, None);
        let issued = prepared_now(&mut e);
        let read = order_status_read(&issued).expect("sizing precedes the modify");
        answer_order_status(&mut e, &read);
        let (preparation, request) = e
            .drain_actions()
            .find_map(|a| match a {
                Action::ManagedHttp(a) => match *a {
                    HttpAction::Prepare {
                        preparation,
                        request,
                        ..
                    } if request.url.ends_with("/exchange") => Some((preparation, request)),
                    _ => None,
                },
                _ => None,
            })
            .expect("the modify owns a prepared route before the deadline");
        e.http_prepared(
            2001.0,
            preparation,
            Prepared {
                id: request.id.0,
                expires_at: None,
            },
        );
        let permit = e
            .drain_actions()
            .find_map(|a| match a {
                Action::ManagedHttp(a) => match *a {
                    HttpAction::Bind { permit, .. } => Some(permit),
                    _ => None,
                },
                _ => None,
            })
            .expect("signed modify bound before the deadline");
        let parent = json!({"channel":"orderUpdates","data":[{"order":{
            "coin":"BTC","oid":linked_id,"side":"B","limitPx":"90","origSz":"1","sz":"1","orderType":"Limit","reduceOnly":false,
            "children":[{"oid":if linked_id == 9 {10} else {9}}]
        },"status":"open"}]});
        message(&mut e, socket, 2001.0, &parent.to_string());
        assert!(
            e.claim_http(2001.0, permit).is_err(),
            "newly observed linkage must veto the held write"
        );
        let actions = prepared_now(&mut e);
        assert_eq!(exchange_writes(&actions), 0, "{actions:?}");
        let error = failed(&actions).expect("refused");
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
        assert_eq!(e.store().order("9").unwrap().price, 90.0);
    }
}

#[test]
fn terminal_parent_link_evidence_still_fences_its_live_child() {
    let (mut e, socket) = ready("disabled");
    let child = json!({"coin":"BTC","oid":10,"side":"A","limitPx":"70","origSz":"1","sz":"1","reduceOnly":true,"orderType":"Stop Market","triggerPx":"80","children":[]});
    resting(&mut e, socket, child);
    let mut parent = limit("B", "90", "1", "1", "Gtc");
    parent["children"] = json!([{"oid":10}]);
    let frame =
        json!({"channel":"orderUpdates","data":[{"order":parent,"status":"filled"}]}).to_string();
    message(&mut e, socket, 2000.0, &frame);
    prepared_now(&mut e);
    e.handle(
        2001.0,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: "10".into(),
            price: Some(75.0),
            amount: None,
        }),
    );
    let output = fire_timers(&mut e);
    assert_eq!(exchange_writes(&output), 0);
    assert!(failed(&output).unwrap().message.contains("attached"));
}

#[test]
fn linkage_after_a_sent_cancel_never_vetoes_its_replacement_and_reports_unknown_protection() {
    use safe_cex_engine::request_context::{Claim, HttpAction, Prepared};
    support::answer_final_by_hand();
    for after_bind in [false, true] {
        let (mut e, socket) = ready("disabled");
        resting(&mut e, socket, limit("B", "90", "1", "1", "Gtc"));
        amend(&mut e, 105.0, None);
        let cancel = write(&mut e);
        assert_eq!(body(&cancel)["action"]["type"], "cancel");
        let late = json!({"channel":"orderUpdates","data":[{"order":{
            "coin":"BTC","oid":9,"side":"B","limitPx":"90","origSz":"1","sz":"1","reduceOnly":false,"orderType":"Limit","children":[{"oid":10}]
        },"status":"open"}]}).to_string();
        if !after_bind {
            message(&mut e, socket, 2002.0, &late);
        }
        reply(
            &mut e,
            &cancel,
            200,
            r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#,
        );
        let read = order_status_read(&prepared_now(&mut e)).expect("final fills");
        support::answer_final(&mut e, &read, "canceled", 1., 1.);
        let replacement = if after_bind {
            let at = safe_cex_engine::test_support::dispatch_now(&e) + 1000.0;
            e.prepare_dispatch(at);
            let (preparation, request) = e
                .drain_actions()
                .find_map(|a| match a {
                    Action::ManagedHttp(a) => match *a {
                        HttpAction::Prepare {
                            preparation,
                            request,
                            ..
                        } if request.url.ends_with("/exchange") => Some((preparation, request)),
                        _ => None,
                    },
                    _ => None,
                })
                .expect("replacement prepared after acknowledged cancellation");
            e.http_prepared(
                at,
                preparation,
                Prepared {
                    id: request.id.0,
                    expires_at: None,
                },
            );
            let (permit, bound) = e
                .drain_actions()
                .find_map(|a| match a {
                    Action::ManagedHttp(a) => match *a {
                        HttpAction::Bind {
                            permit, request, ..
                        } => Some((permit, request)),
                        _ => None,
                    },
                    _ => None,
                })
                .expect("replacement bound");
            message(&mut e, socket, at, &late);
            match e
                .claim_http(at, permit)
                .expect("linkage cannot veto after the source cancel")
            {
                Claim::Released(_) => bound,
                other => panic!("replacement must be released: {other:?}"),
            }
        } else {
            write(&mut e)
        };
        assert_eq!(body(&replacement)["action"]["type"], "order");
        reply(
            &mut e,
            &replacement,
            200,
            &statuses(json!([{"resting":{"oid":12}}])),
        );
        let output = prepared_now(&mut e);
        let error = failed(&output).expect("late native protection is explicitly unknown");
        assert_ne!(error.outcome, Some(Outcome::NotSent), "{error:?}");
        assert!(error.message.starts_with("Order replaced."), "{error:?}");
        assert!(error.message.contains("check TP/SL"), "{error:?}");
        assert!(
            error
                .partial
                .as_ref()
                .is_some_and(|partial| partial.order_ids.contains(&"12".into())),
            "{error:?}"
        );
        assert!(
            matches!(rows(&error).as_slice(),[ElementResult::Applied {..},ElementResult::Placed {order_ids}] if order_ids==&["12"]),
            "{error:?}"
        );
        assert!(e.store().order("9").is_none());
        assert!(e.store().order("12").is_some());
        assert_eq!(exchange_writes(&output), 0);
    }
}

#[test]
fn linkage_after_a_native_modify_keeps_accepted_identity_and_warns_about_protection() {
    let (mut e, socket) = ready("disabled");
    resting(&mut e, socket, limit("B", "90", "1", "1", "Gtc"));
    amend(&mut e, 85.0, None);
    let modify = write(&mut e);
    assert_eq!(body(&modify)["action"]["type"], "batchModify");
    let mut parent = limit("B", "90", "1", "1", "Gtc");
    parent["children"] = json!([{"oid":10}]);
    message(
        &mut e,
        socket,
        2002.0,
        &json!({"channel":"orderUpdates","data":[{"order":parent,"status":"open"}]}).to_string(),
    );
    reply(
        &mut e,
        &modify,
        200,
        &statuses(json!([{"resting":{"oid":12}}])),
    );
    let output = prepared_now(&mut e);
    let error =
        failed(&output).expect("accepted write still warns about unknown attached protection");
    assert_ne!(error.outcome, Some(Outcome::NotSent));
    assert!(error.message.starts_with("Order replaced."), "{error:?}");
    assert!(error.message.contains("check TP/SL"), "{error:?}");
    assert!(
        error
            .partial
            .as_ref()
            .is_some_and(|p| p.order_ids.contains(&"12".into())),
        "{error:?}"
    );
    assert!(
        matches!(rows(&error).as_slice(),[ElementResult::Applied {target_order_id:Some(id),..}] if id=="9"),
        "{error:?}"
    );
    assert!(e.store().order("12").is_some());
    assert_eq!(exchange_writes(&output), 0);
}

#[test]
fn late_linkage_warning_survives_a_definite_replacement_refusal() {
    let (mut e, socket) = ready("disabled");
    resting(&mut e, socket, limit("B", "90", "1", "1", "Gtc"));
    amend(&mut e, 105.0, None);
    let cancel = write(&mut e);
    assert_eq!(body(&cancel)["action"]["type"], "cancel");
    let mut parent = limit("B", "90", "1", "1", "Gtc");
    parent["children"] = json!([{"oid":10}]);
    message(
        &mut e,
        socket,
        2002.0,
        &json!({"channel":"orderUpdates","data":[{"order":parent,"status":"open"}]}).to_string(),
    );
    reply(
        &mut e,
        &cancel,
        200,
        r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#,
    );
    let replacement = write(&mut e);
    assert_eq!(body(&replacement)["action"]["type"], "order");
    reply(
        &mut e,
        &replacement,
        200,
        &statuses(json!([{"error":"Order must have minimum value of $10."}])),
    );
    let output = prepared_now(&mut e);
    let error = failed(&output).expect("late linkage must remain visible after native refusal");
    // Cancel applied, placement declined: the known partial keeps its protection warning.
    assert_eq!(error.outcome, None, "{error:?}");
    assert!(
        error
            .message
            .contains("cancelled and its replacement was declined"),
        "{error:?}"
    );
    assert!(
        error
            .venue_message
            .as_deref()
            .is_some_and(|text| text.contains("minimum value of $10")),
        "{error:?}"
    );
    assert!(
        error.message.contains("Attached protection")
            && error.message.contains("Check open orders"),
        "{error:?}"
    );
    assert!(
        matches!(
            rows(&error).as_slice(),
            [ElementResult::Applied { .. }, ElementResult::NotSent { .. }]
        ),
        "{error:?}"
    );
    assert!(
        error
            .message
            .contains("Order must have minimum value of $10."),
        "{error:?}"
    );
    assert!(!error.message.contains("may still be open"), "{error:?}");
    assert_eq!(error.protection, None);
    assert!(e.store().order("9").is_none());
    assert_eq!(exchange_writes(&output), 0);
}

#[test]
fn late_linkage_warning_survives_unknown_replacement_results() {
    for lost_reply in [true, false] {
        for linked in [false, true] {
            let (mut e, socket) = ready("disabled");
            resting(&mut e, socket, limit("B", "90", "1", "1", "Gtc"));
            amend(&mut e, 105.0, None);
            let cancel = write(&mut e);
            assert_eq!(body(&cancel)["action"]["type"], "cancel");
            reply(
                &mut e,
                &cancel,
                200,
                r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#,
            );
            if linked {
                let mut parent = limit("B", "90", "1", "1", "Gtc");
                parent["children"] = json!([{"oid":10}]);
                let at = safe_cex_engine::test_support::dispatch_now(&e) + 1.0;
                message(&mut e, socket, at,
                    &json!({"channel":"orderUpdates","data":[{"order":parent,"status":"canceled"}]}).to_string());
            }
            let replacement = write(&mut e);
            assert_eq!(body(&replacement)["action"]["type"], "order");
            if lost_reply {
                let at = safe_cex_engine::test_support::dispatch_now(&e) + 1.0;
                e.handle(
                    at,
                    Event::HttpFailed {
                        request: replacement.id,
                        error: "reply lost after replacement release",
                    },
                );
            } else {
                reply(&mut e, &replacement, 500, "not a readable venue reply");
            }
            let output = prepared_now(&mut e);
            let error = failed(&output).expect("one uncertain terminal after claimed replacement");
            assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
            assert!(
                matches!(
                    rows(&error).as_slice(),
                    [ElementResult::Applied { .. }, ElementResult::Unknown { .. }]
                ),
                "{error:?}"
            );
            assert!(
                error
                    .partial
                    .as_ref()
                    .is_none_or(|partial| partial.order_ids.is_empty()),
                "{error:?}"
            );
            assert_eq!(error.protection, None);
            assert!(e.store().order("9").is_none());
            assert_eq!(exchange_writes(&output), 0);
            if linked {
                assert!(
                    error.message.contains("TP/SL") && error.message.contains("Check open orders"),
                    "lost_reply={lost_reply}: {error:?}"
                );
            } else {
                let cause = if lost_reply {
                    "reply lost after replacement release; Your BTC-PERP order was cancelled, but its replacement wasn’t confirmed"
                } else {
                    ""
                };
                assert_eq!(
                    safe_cex_engine::test_support::named_cause(&error.message, ENGINE_UNKNOWN_TEXT),
                    cause
                );
                assert!(!error.message.contains("TP/SL"), "{error:?}");
            }
        }
    }
}

#[test]
fn late_linkage_with_a_lost_cancel_reply_never_releases_a_replacement() {
    let (mut e, socket) = ready("disabled");
    resting(&mut e, socket, limit("B", "90", "1", "1", "Gtc"));
    amend(&mut e, 105.0, None);
    let cancel = write(&mut e);
    assert_eq!(body(&cancel)["action"]["type"], "cancel");
    let mut parent = limit("B", "90", "1", "1", "Gtc");
    parent["children"] = json!([{"oid":10}]);
    let at = safe_cex_engine::test_support::dispatch_now(&e) + 1.0;
    message(
        &mut e,
        socket,
        at,
        &json!({"channel":"orderUpdates","data":[{"order":parent,"status":"open"}]}).to_string(),
    );
    e.handle(
        at + 1.0,
        Event::HttpFailed {
            request: cancel.id,
            error: "cancel reply lost",
        },
    );
    let output = fire_timers(&mut e);
    let error = failed(&output).expect("lost cancel remains uncertain");
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
    assert_eq!(
        safe_cex_engine::test_support::named_cause(&error.message, ENGINE_UNKNOWN_TEXT),
        "cancel reply lost"
    );
    assert!(
        matches!(
            rows(&error).as_slice(),
            [ElementResult::Unknown { .. }, ElementResult::NotSent { .. }]
        ),
        "{error:?}"
    );
    assert!(
        error
            .partial
            .as_ref()
            .is_none_or(|partial| partial.order_ids.is_empty()),
        "{error:?}"
    );
    assert_eq!(exchange_writes(&output), 0);
}

#[test]
fn late_rest_linkage_on_a_suppressed_source_warns_after_an_unknown_replacement() {
    let (mut e, socket) = ready("disabled");
    resting(&mut e, socket, limit("B", "90", "1", "1", "Gtc"));
    amend(&mut e, 105.0, None);
    let cancel = write(&mut e);
    assert_eq!(body(&cancel)["action"]["type"], "cancel");
    reply(
        &mut e,
        &cancel,
        200,
        r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#,
    );
    let replacement = write(&mut e);
    assert_eq!(body(&replacement)["action"]["type"], "order");
    assert!(e.store().order("9").is_none());
    let at = safe_cex_engine::test_support::dispatch_now(&e) + 1.0;
    e.handle(
        at,
        Event::Command(Command::Venue {
            command: 8,
            action: safe_cex_engine::VenueAction::RefreshOrders {
                symbols: Some(vec!["BTC-PERP".into()]),
            },
        }),
    );
    let actions = fire_timers(&mut e);
    let read = actions
        .iter()
        .find_map(|action| match action {
            Action::Http(request) if kind(request) == "frontendOpenOrders" => Some(request),
            _ => None,
        })
        .expect("physical REST read while the captured replacement is in flight");
    let mut parent = limit("B", "90", "1", "1", "Gtc");
    parent["children"] = json!([{"oid":10}]);
    reply(&mut e, read, 200, &json!([parent]).to_string());
    prepared_now(&mut e);
    assert!(
        e.store().order("9").is_none(),
        "REST cannot resurrect the cancelled financial row"
    );
    let at = safe_cex_engine::test_support::dispatch_now(&e) + 1.0;
    e.handle(
        at,
        Event::HttpFailed {
            request: replacement.id,
            error: "replacement reply lost after late REST metadata",
        },
    );
    let actions = prepared_now(&mut e);
    let error =
        failed(&actions).expect("unknown replacement retains the late REST protection warning");
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
    assert!(
        error.message.contains("TP/SL") && error.message.contains("Check open orders"),
        "{error:?}"
    );
    assert!(
        matches!(
            rows(&error).as_slice(),
            [ElementResult::Applied { .. }, ElementResult::Unknown { .. }]
        ),
        "{error:?}"
    );
    assert!(
        error
            .partial
            .as_ref()
            .is_none_or(|partial| partial.order_ids.is_empty()),
        "{error:?}"
    );
    assert_eq!(exchange_writes(&actions), 0);
}

fn quote(
    e: &mut Engine<Hyperliquid>,
    socket: safe_cex_engine::SocketId,
    coin: &str,
    time: f64,
    bid: f64,
    ask: f64,
) {
    let symbol = if coin == "BTC" {
        "BTC-PERP"
    } else {
        "XYZ|FOO-PERP"
    };
    let now = safe_cex_engine::test_support::dispatch_now(e).max(1900.);
    e.handle(
        now,
        Event::Command(Command::SubscribeOrderBook {
            symbol: symbol.into(),
        }),
    );
    prepared_now(e);
    message(e, socket, now + 1., &json!({"channel":"bbo","data":{"coin":coin,"time":time,"bbo":[{"px":bid.to_string(),"sz":"1","n":1},{"px":ask.to_string(),"sz":"1","n":1}]}}).to_string());
    prepared_now(e);
}

#[test]
fn hip3_alo_amend_refuses_crossing_wire_price_and_missing_or_stale_quotes() {
    for (side, price, quote_at, bid, ask) in [
        ("B", 49.0, Some(1900.), 48., 49.),
        ("A", 51.0, Some(1900.), 51., 52.),
        // Both raw prices are passive against the quote; wire rounding crosses.
        ("B", 49.00051, Some(1900.), 48., 49.001),
        ("A", 51.00001, Some(1900.), 51., 52.),
        ("B", 45., None, 48., 49.),
        ("B", 45., Some(-10_000.), 48., 49.),
    ] {
        let (mut e, socket) = ready_with_dex("disabled", true);
        let mut row = limit(side, if side == "B" { "40" } else { "60" }, "1", "1", "Alo");
        row["coin"] = json!("xyz:FOO");
        // Keep mid and mark deceptively passive, as the old preflight did.
        e.store_mut().update_ticker("XYZ|FOO-PERP", |t| {
            t.mark = if side == "B" { 100. } else { 1. };
            t.mid_price = if price == 49. { None } else { Some(t.mark) };
        });
        if let Some(at) = quote_at {
            quote(&mut e, socket, "xyz:FOO", at, bid, ask);
        }
        resting(&mut e, socket, row);
        amend(&mut e, price, None);
        let mut actions = prepared_now(&mut e);
        if let Some(read) = order_status_read(&actions) {
            answer_order_status(&mut e, &read);
            actions.extend(fire_timers(&mut e));
        }
        if let Some(read) = actions.iter().find_map(|a| match a {
            Action::Http(r) if kind(r) == "l2Book" => Some(r.clone()),
            _ => None,
        }) {
            reply(&mut e, &read, 503, "unavailable");
            actions.extend(fire_timers(&mut e));
        }
        assert_eq!(
            exchange_writes(&actions),
            0,
            "{side}/{price}/{quote_at:?}: {actions:?}"
        );
        let error = failed(&actions).expect("preflight refusal");
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
        // Dispatch and post-read refusals alike name a builder-DEX perp limit.
        assert_eq!(
            error.amend_target,
            Some(safe_cex_engine::error::AmendTarget::new(
                safe_cex_engine::model::OrderType::Limit,
                false,
                safe_cex_engine::error::MarketClass::BuilderPerp,
            )),
            "{side}/{price}/{quote_at:?}"
        );
        assert!(
            error
                .message
                .contains(if quote_at.is_none() || quote_at == Some(-10_000.) {
                    "fresh"
                } else {
                    "post-only"
                }),
            "{error:?}"
        );
        assert!(e.store().order("9").is_some());
    }
}

#[test]
fn fresh_hip3_quotes_allow_passive_wire_prices_with_or_without_mid() {
    for (side, price) in [("B", 45.), ("A", 55.)] {
        for mid in [None, Some(50.)] {
            let (mut e, socket) = ready_with_dex("disabled", true);
            let mut row = limit(side, if side == "B" { "40" } else { "60" }, "1", "1", "Alo");
            row["coin"] = json!("xyz:FOO");
            quote(&mut e, socket, "xyz:FOO", 1900., 49., 51.);
            e.store_mut()
                .update_ticker("XYZ|FOO-PERP", |t| t.mid_price = mid);
            resting(&mut e, socket, row);
            amend(&mut e, price, None);
            let request = write(&mut e);
            assert_eq!(body(&request)["action"]["type"], "batchModify");
            assert_eq!(
                body(&request)["action"]["modifies"][0]["order"]["p"],
                price.to_string()
            );
        }
    }
}

#[test]
fn a_quote_that_crosses_or_expires_during_sizing_refuses_before_the_modify() {
    for stale in [false, true] {
        let (mut e, socket) = ready("disabled");
        resting(&mut e, socket, limit("B", "90", "1", "1", "Alo"));
        amend(&mut e, 85., None);
        let issued = prepared_now(&mut e);
        let read = order_status_read(&issued).expect("sizing");
        if stale {
            e.prepare_dispatch(6901.);
        } else {
            quote(&mut e, socket, "BTC", 2001., 79., 80.);
        }
        answer_order_status(&mut e, &read);
        let actions = fire_timers(&mut e);
        assert_eq!(exchange_writes(&actions), 0);
        let error = failed(&actions).expect("refused");
        assert_eq!(error.outcome, Some(Outcome::NotSent));
        assert!(
            error
                .message
                .contains(if stale { "fresh" } else { "post-only" }),
            "{error:?}"
        );
        assert!(
            !unknown_event(&actions),
            "a refusal must not report uncertainty"
        );
        assert!(
            rows(&error)
                .iter()
                .all(|row| matches!(row, ElementResult::NotSent { .. })),
            "{error:?}"
        );
        assert!(e.store().order("9").is_some());
        assert_next_edit_is_not_fenced(&mut e, socket);
    }
}

#[test]
fn a_quote_that_crosses_or_expires_after_signing_vetoes_the_final_claim() {
    use safe_cex_engine::request_context::{HttpAction, Prepared};
    for stale in [false, true] {
        let (mut e, socket) = ready("disabled");
        resting(&mut e, socket, limit("B", "90", "1", "1", "Gtc"));
        amend(&mut e, 85., None);
        let issued = prepared_now(&mut e);
        answer_order_status(&mut e, &order_status_read(&issued).expect("sizing"));
        let (preparation, request) = e
            .drain_actions()
            .find_map(|a| match a {
                Action::ManagedHttp(a) => match *a {
                    HttpAction::Prepare {
                        preparation,
                        request,
                        ..
                    } if request.url.ends_with("/exchange") => Some((preparation, request)),
                    _ => None,
                },
                _ => None,
            })
            .expect("prepared modify");
        e.http_prepared(
            2001.,
            preparation,
            Prepared {
                id: request.id.0,
                expires_at: None,
            },
        );
        let permit = e
            .drain_actions()
            .find_map(|a| match a {
                Action::ManagedHttp(a) => match *a {
                    HttpAction::Bind { permit, .. } => Some(permit),
                    _ => None,
                },
                _ => None,
            })
            .expect("bound modify");
        if !stale {
            quote(&mut e, socket, "BTC", 2001., 79., 80.);
        }
        assert!(
            e.claim_http(if stale { 6901. } else { 2200. }, permit)
                .is_err()
        );
        let actions = prepared_now(&mut e);
        assert_eq!(exchange_writes(&actions), 0);
        let error = failed(&actions).expect("visible veto");
        assert_eq!(error.outcome, Some(Outcome::NotSent));
        assert!(
            !unknown_event(&actions),
            "a refused claim must not report uncertainty"
        );
        assert!(
            rows(&error)
                .iter()
                .all(|row| matches!(row, ElementResult::NotSent { .. })),
            "{error:?}"
        );
        assert!(
            error
                .message
                .contains(if stale { "fresh" } else { "post-only" }),
            "{error:?}"
        );
        assert!(e.store().order("9").is_some());
        assert_next_edit_is_not_fenced(&mut e, socket);
    }
}

#[test]
fn native_amend_quote_age_uses_corrected_protocol_time() {
    for (raw, offset) in [(2001., 60_000.), (10_001., -8_000.)] {
        let (mut e, socket) = ready("disabled");
        resting(&mut e, socket, limit("B", "90", "1", "1", "Alo"));
        e.prepare_dispatch(raw - 1.);
        assert!(e.sync_host_time(raw - 1., raw - 1. + offset));
        quote(&mut e, socket, "BTC", raw + offset - 101., 99., 101.);
        e.handle(
            raw + 1.,
            Event::Command(Command::AmendOrder {
                command: 7,
                id: "9".into(),
                price: Some(85.),
                amount: None,
            }),
        );
        let issued = prepared_now(&mut e);
        let read =
            order_status_read(&issued).unwrap_or_else(|| panic!("offset={offset}: {issued:?}"));
        answer_order_status(&mut e, &read);
        let actions = fire_timers(&mut e);
        let request = actions
            .iter()
            .find_map(|a| match a {
                Action::Http(r) if r.url.ends_with("/exchange") => Some(r),
                _ => None,
            })
            .unwrap_or_else(|| panic!("offset={offset}: {actions:?}"));
        assert_eq!(body(request)["action"]["type"], "batchModify");
    }
}

#[test]
fn native_amend_quote_allows_bounded_future_skew_but_refuses_large_skew() {
    for (quote_time, allowed) in [(2500., true), (4000., false)] {
        let (mut e, socket) = ready("disabled");
        resting(&mut e, socket, limit("B", "90", "1", "1", "Alo"));
        quote(&mut e, socket, "BTC", quote_time, 99., 101.);
        amend(&mut e, 85., None);
        if allowed {
            assert_eq!(body(&write(&mut e))["action"]["type"], "batchModify");
        } else {
            let mut actions = fire_timers(&mut e);
            if let Some(read) = order_status_read(&actions) {
                answer_order_status(&mut e, &read);
                actions.extend(fire_timers(&mut e));
            }
            if let Some(read) = actions.iter().find_map(|a| match a {
                Action::Http(r) if kind(r) == "l2Book" => Some(r.clone()),
                _ => None,
            }) {
                reply(&mut e, &read, 503, "unavailable");
                actions.extend(fire_timers(&mut e));
            }
            assert_eq!(exchange_writes(&actions), 0);
            assert_eq!(failed(&actions).unwrap().outcome, Some(Outcome::NotSent));
        }
    }
}

fn assert_linked_warning(error: &VenueError) {
    assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
    assert_eq!(
        error.cause_code,
        Some(safe_cex_engine::ErrorCause::ProtectiveAmendRefused),
        "an expected linked-order refusal is a typed warning (DZG): {error:?}"
    );
    assert!(error.message.contains("attached"), "{error:?}");
    assert!(error.message.contains("on Hyperliquid"), "{error:?}");
}

/// An entry streamed with its TP/SL children, and the stop leg itself.
fn linked_entry() -> (Engine<Hyperliquid>, safe_cex_engine::SocketId) {
    let (mut e, socket) = ready("disabled");
    resting(&mut e, socket, linked_entry_row("1"));
    let child = json!({"coin":"BTC","oid":10,"side":"A","limitPx":"70","origSz":"1","sz":"1","reduceOnly":true,"orderType":"Stop Market","triggerPx":"80","children":[]});
    resting(&mut e, socket, child);
    (e, socket)
}
fn linked_entry_row(left: &str) -> Value {
    let mut parent = limit("B", "90", "1", left, "Gtc");
    parent["children"] = json!([{"oid":10,"orderType":"Stop Market","triggerPx":"80"}]);
    parent
}
fn amend_linked(e: &mut Engine<Hyperliquid>, id: &str, price: f64, amount: Option<f64>) {
    e.handle(
        2001.0,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: id.into(),
            price: Some(price),
            amount,
        }),
    );
}
fn answer_linked_sizing(e: &mut Engine<Hyperliquid>, actions: &[Action], left: &str) {
    let read = order_status_read(actions).expect("sizing read");
    reply(
        e,
        &read,
        200,
        &json!({"status":"order","order":{"order":linked_entry_row(left),"status":"open"}})
            .to_string(),
    );
}

#[test]
fn a_price_only_amend_of_an_unfilled_linked_entry_is_one_native_modify() {
    let (mut e, _) = linked_entry();
    amend_linked(&mut e, "9", 85.0, None);
    let issued = fire_timers(&mut e);
    assert!(failed(&issued).is_none(), "{issued:?}");
    answer_linked_sizing(&mut e, &issued, "1");
    let output = fire_timers(&mut e);
    let request = output
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => Some(r.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("kept-children modify: {output:?}"));
    let action = &body(&request)["action"];
    assert_eq!(action["type"], "batchModify", "{action}");
    assert_eq!(action["modifies"][0]["oid"], 9);
    assert_eq!(action["modifies"][0]["order"]["s"], "1");
    // Live 2026-12-09: HL rests the new oid with the same children under it.
    reply(
        &mut e,
        &request,
        200,
        &statuses(json!([{"resting":{"oid":12}}])),
    );
    let actions = prepared_now(&mut e);
    let result = done(&actions).unwrap_or_else(|| panic!("applied: {actions:?}"));
    assert_eq!(result["orderIds"], json!(["12"]));
    assert!(!unknown_event(&actions));
    assert_eq!(e.store().order("12").unwrap().price, 85.0);
    assert!(e.store().order("10").is_some(), "the leg stays");

    // The new oid is a linked entry too: moving it past the market still refuses.
    e.handle(
        2600.0,
        Event::Command(Command::AmendOrder {
            command: 8,
            id: "12".into(),
            price: Some(102.0),
            amount: None,
        }),
    );
    let actions = prepared_now(&mut e);
    let refused = actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 8, error }) => Some(error),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{actions:?}"));
    assert_linked_warning(refused);
    assert!(
        refused.message.contains("unfilled order's price"),
        "{refused:?}"
    );
}

/// The entry's TP/SL keep their own size, so a fill between the read and the modify only
/// shrinks the entry (TEAL-1185).
#[test]
fn a_fill_in_the_gap_cuts_a_linked_entry_and_keeps_its_children() {
    support::answer_final_by_hand();
    let (mut e, _) = linked_entry();
    amend_linked(&mut e, "9", 85.0, None);
    let issued = fire_timers(&mut e);
    answer_linked_sizing(&mut e, &issued, "1");
    let mut request = action_write(&fire_timers(&mut e));
    for (oid, open, size) in [(12, 0.6, Some("0.6")), (13, 0.6, None)] {
        reply(
            &mut e,
            &request,
            200,
            &statuses(json!([{"resting":{"oid":oid}}])),
        );
        let read = order_status_read(&prepared_now(&mut e)).expect("final fills");
        let orig = if size.is_some() { 1. } else { 0.6 };
        support::answer_final(&mut e, &read, "canceled", orig, open);
        let actions = fire_timers(&mut e);
        match size {
            Some(size) => {
                request = action_write(&actions);
                let modify = &body(&request)["action"]["modifies"][0];
                assert_eq!(
                    (&modify["oid"], &modify["order"]["s"]),
                    (&json!(12), &json!(size))
                );
            }
            None => {
                let result = done(&actions).unwrap_or_else(|| panic!("applied: {actions:?}"));
                assert_eq!(result["orderIds"], json!(["13"]));
            }
        }
    }
    assert!(e.store().order("10").is_some(), "the leg stays");
}

/// A listing that shows an entry already partly filled refuses, whatever its status says.
#[test]
fn a_partly_filled_linked_entry_is_refused_by_the_listing() {
    support::answer_listing_by_hand();
    let (mut e, _) = linked_entry();
    amend_linked(&mut e, "9", 85.0, None);
    let issued = fire_timers(&mut e);
    answer_linked_sizing(&mut e, &issued, "1");
    let listing = fire_timers(&mut e)
        .into_iter()
        .find_map(|a| match a {
            Action::Http(r) if kind(&r) == "frontendOpenOrders" => Some(r),
            _ => None,
        })
        .expect("listing");
    reply(
        &mut e,
        &listing,
        200,
        r#"[{"coin":"BTC","oid":9,"origSz":"1","sz":"0.6"}]"#,
    );
    let actions = fire_timers(&mut e);
    assert_eq!(exchange_writes(&actions), 0);
    assert_linked_warning(&failed(&actions).expect("refused"));
}

#[test]
fn a_lost_reply_to_an_admitted_entry_modify_warns_about_its_protection() {
    let (mut e, _) = linked_entry();
    amend_linked(&mut e, "9", 85.0, None);
    let issued = fire_timers(&mut e);
    answer_linked_sizing(&mut e, &issued, "1");
    let output = fire_timers(&mut e);
    let request = output
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => Some(r.clone()),
            _ => None,
        })
        .expect("kept-children modify");
    e.handle(
        2400.0,
        Event::HttpFailed {
            request: request.id,
            error: "modify reply lost after dispatch",
        },
    );
    let actions = prepared_now(&mut e);
    let error = failed(&actions).unwrap_or_else(|| panic!("{actions:?}"));
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
    assert!(
        error
            .message
            .contains("Attached protection could not be confirmed"),
        "{error:?}"
    );
}

/// An admitted entry modify's single write, answered with `answer`.
fn answer_admitted_entry_modify(answer: &str) -> (Engine<Hyperliquid>, Vec<Action>) {
    let (mut e, _) = linked_entry();
    amend_linked(&mut e, "9", 85.0, None);
    let issued = fire_timers(&mut e);
    answer_linked_sizing(&mut e, &issued, "1");
    let output = fire_timers(&mut e);
    let request = output
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => Some(r.clone()),
            _ => None,
        })
        .expect("kept-children modify");
    reply(
        &mut e,
        &request,
        200,
        &statuses(json!([{ "error": answer }])),
    );
    let actions = prepared_now(&mut e);
    (e, actions)
}

#[test]
fn an_admitted_entry_modify_refused_after_its_cancel_names_the_cancel_and_the_reason() {
    let (e, actions) = answer_admitted_entry_modify(
        "Error placing new order during modify: Order must have minimum value of $10. asset=0",
    );
    let error = failed(&actions).unwrap_or_else(|| panic!("{actions:?}"));
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
    assert!(
        error
            .message
            .contains("Your BTC-PERP order was cancelled and its replacement was declined"),
        "{error:?}"
    );
    assert!(error.message.contains("minimum value of $10"), "{error:?}");
    assert!(
        error
            .message
            .contains("Attached protection could not be confirmed"),
        "{error:?}"
    );
    assert!(!error.message.contains("may still be open"), "{error:?}");
    assert!(
        !error.message.contains("Error placing new order"),
        "{error:?}"
    );
    assert!(
        error
            .venue_message
            .as_deref()
            .is_some_and(|text| text.contains("minimum value of $10")),
        "{error:?}"
    );
    assert!(
        matches!(
            rows(&error).as_slice(),
            [ElementResult::Applied { effect: safe_cex_engine::write_plan::AppliedEffect::Cancel, target_order_id: Some(id), .. }] if id == "9"
        ),
        "{error:?}"
    );
    assert!(e.store().order("9").is_none());
    assert_eq!(exchange_writes(&actions), 0, "never resent: {actions:?}");
}

#[test]
fn an_admitted_entry_modify_refused_before_its_cancel_leaves_the_entry_unchanged() {
    let (e, actions) =
        answer_admitted_entry_modify("Price must be divisible by tick size. asset=0");
    let error = failed(&actions).unwrap_or_else(|| panic!("{actions:?}"));
    assert_eq!(error.outcome, Some(Outcome::Rejected), "{error:?}");
    assert!(
        error
            .message
            .starts_with("Your BTC-PERP order was not changed"),
        "{error:?}"
    );
    assert!(
        error
            .message
            .contains("Price must be divisible by tick size"),
        "{error:?}"
    );
    assert!(!error.message.contains("cancelled"), "{error:?}");
    assert!(
        matches!(rows(&error).as_slice(), [ElementResult::NotSent { .. }]),
        "{error:?}"
    );
    assert_eq!(e.store().order("9").unwrap().price, 90.0);
    assert_eq!(exchange_writes(&actions), 0, "never resent: {actions:?}");
}

#[test]
fn linked_amends_hl_cannot_carry_are_typed_warning_refusals() {
    // (target, price, amount, sizing left): leg, resize, crossing price, partly filled.
    for (target, price, amount, left) in [
        ("10", 75.0, None, None),
        ("9", 85.0, Some(2.0), None),
        ("9", 102.0, None, None),
        ("9", 85.0, None, Some("0.5")),
    ] {
        let (mut e, _) = linked_entry();
        amend_linked(&mut e, target, price, amount);
        let mut output = fire_timers(&mut e);
        if let Some(left) = left {
            answer_linked_sizing(&mut e, &output, left);
            output = fire_timers(&mut e);
        }
        assert_eq!(exchange_writes(&output), 0, "{target} {price}");
        assert_linked_warning(
            &failed(&output).unwrap_or_else(|| panic!("{target} {price}: {output:?}")),
        );
        assert!(!unknown_event(&output));
        assert_eq!(e.store().order("9").unwrap().price, 90.0);
    }
}

#[test]
fn children_first_seen_by_the_sizing_read_admit_only_a_kept_children_modify() {
    for (left, sends) in [("1", true), ("0.5", false)] {
        let (mut e, socket) = ready("disabled");
        resting(&mut e, socket, limit("B", "90", "1", "1", "Gtc"));
        amend(&mut e, 85.0, None);
        let issued = fire_timers(&mut e);
        answer_linked_sizing(&mut e, &issued, left);
        let output = fire_timers(&mut e);
        assert_eq!(exchange_writes(&output), usize::from(sends), "{output:?}");
        if !sends {
            assert_linked_warning(&failed(&output).expect("refused"));
            assert!(!unknown_event(&output));
            assert_eq!(e.store().order("9").unwrap().price, 90.0);
        }
    }
}

#[test]
fn a_stale_streamed_quote_is_reread_before_the_write() {
    let (mut e, socket) = ready("disabled");
    let frame = json!({"channel":"orderUpdates","data":[{"order":limit("B", "90", "1", "1", "Gtc"),"status":"open"}]});
    message(&mut e, socket, 1900.0, &frame.to_string());
    prepared_now(&mut e);
    // HL pushes bbo only on change: this quiet book is already stale at sizing.
    quote(&mut e, socket, "BTC", 2001. - 5_300., 99., 101.);
    amend(&mut e, 85.0, None);
    let issued = fire_timers(&mut e);
    let read = order_status_read(&issued).expect("sizing read");
    answer_order_status(&mut e, &read);
    let output = fire_timers(&mut e);
    assert_eq!(exchange_writes(&output), 0, "{output:?}");
    assert!(failed(&output).is_none(), "{output:?}");
    let depth = output
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if kind(r) == "l2Book" => Some(r.clone()),
            _ => None,
        })
        .expect("a stale quote is read again");
    let at = safe_cex_engine::test_support::dispatch_now(&e);
    reply(
        &mut e,
        &depth,
        200,
        &json!({"coin":"BTC","time":at,"levels":[
            [{"px":"99","sz":"1","n":1}],[{"px":"101","sz":"1","n":1}]
        ]})
        .to_string(),
    );
    let output = fire_timers(&mut e);
    assert_eq!(exchange_writes(&output), 1, "{output:?}");
}

#[test]
fn a_failed_missing_quote_read_still_uses_a_new_streamed_quote() {
    let (mut e, socket) = ready("disabled");
    let frame = json!({"channel":"orderUpdates","data":[{"order":limit("B", "90", "1", "1", "Gtc"),"status":"open"}]});
    message(&mut e, socket, 1900.0, &frame.to_string());
    prepared_now(&mut e);
    quote(&mut e, socket, "BTC", 2001. - 5_300., 99., 101.);
    amend(&mut e, 85.0, None);
    let issued = fire_timers(&mut e);
    let read = order_status_read(&issued).expect("sizing read");
    answer_order_status(&mut e, &read);
    let output = fire_timers(&mut e);
    let depth = output
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if kind(r) == "l2Book" => Some(r.clone()),
            _ => None,
        })
        .expect("missing quote read");
    quote(&mut e, socket, "BTC", 2001., 99., 101.);
    reply(&mut e, &depth, 429, "rate limited");
    let output = fire_timers(&mut e);
    assert!(failed(&output).is_none(), "{output:?}");
    assert_eq!(exchange_writes(&output), 1, "{output:?}");
}

#[test]
fn a_linked_entry_crossing_the_bbo_but_not_the_mid_is_a_typed_warning() {
    for (tif, side, price, bid, ask) in [
        ("Gtc", "B", 85., 79., 80.),
        ("Alo", "B", 85., 79., 80.),
        ("Gtc", "A", 115., 120., 121.),
        ("Alo", "A", 115., 120., 121.),
    ] {
        let (mut e, socket) = linked_entry();
        // Mid stays 100: path selection admits these prices, but the BBO crosses.
        let mut row = linked_entry_row("1");
        row["tif"] = json!(tif);
        row["side"] = json!(side);
        resting(&mut e, socket, row);
        quote(&mut e, socket, "BTC", 2000., bid, ask);
        amend_linked(&mut e, "9", price, None);
        let actions = fire_timers(&mut e);
        assert_linked_warning(&failed(&actions).expect("linked BBO crossing refused"));
        assert_eq!(exchange_writes(&actions), 0);
        assert!(!unknown_event(&actions));
        assert_eq!(e.store().order("9").unwrap().price, 90.);
    }
}

#[test]
fn a_linked_entry_crossing_the_bbo_during_sizing_is_a_typed_warning() {
    let (mut e, socket) = linked_entry();
    amend_linked(&mut e, "9", 85., None);
    let issued = prepared_now(&mut e);
    quote(&mut e, socket, "BTC", 2001., 79., 80.);
    answer_linked_sizing(&mut e, &issued, "1");
    let actions = fire_timers(&mut e);
    assert_linked_warning(&failed(&actions).expect("linked BBO crossing refused"));
    assert_eq!(exchange_writes(&actions), 0);
    assert!(!unknown_event(&actions));
    assert_eq!(e.store().order("9").unwrap().price, 90.);
}

#[test]
fn a_linked_entry_crossing_the_bbo_after_signing_is_a_typed_warning() {
    use safe_cex_engine::request_context::{HttpAction, Prepared};
    let (mut e, socket) = linked_entry();
    amend_linked(&mut e, "9", 85., None);
    let issued = prepared_now(&mut e);
    answer_linked_sizing(&mut e, &issued, "1");
    let (preparation, request) = e
        .drain_actions()
        .find_map(|a| match a {
            Action::ManagedHttp(a) => match *a {
                HttpAction::Prepare {
                    preparation,
                    request,
                    ..
                } if request.url.ends_with("/exchange") => Some((preparation, request)),
                _ => None,
            },
            _ => None,
        })
        .expect("prepared modify");
    e.http_prepared(
        2001.,
        preparation,
        Prepared {
            id: request.id.0,
            expires_at: None,
        },
    );
    let permit = e
        .drain_actions()
        .find_map(|a| match a {
            Action::ManagedHttp(a) => match *a {
                HttpAction::Bind { permit, .. } => Some(permit),
                _ => None,
            },
            _ => None,
        })
        .expect("bound modify");
    quote(&mut e, socket, "BTC", 2001., 79., 80.);
    assert!(e.claim_http(2200., permit).is_err());
    let actions = prepared_now(&mut e);
    assert_eq!(exchange_writes(&actions), 0);
    let error = failed(&actions).expect("visible veto");
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(
        !unknown_event(&actions),
        "a refused claim must not report uncertainty"
    );
    assert!(
        rows(&error)
            .iter()
            .all(|row| matches!(row, ElementResult::NotSent { .. })),
        "{error:?}"
    );
    assert_linked_warning(&error);
    assert!(e.store().order("9").is_some());
}

#[test]
fn a_fresh_quote_needing_headroom_never_waits_for_an_optional_read() {
    for age in [4_300., 4_800.] {
        let (mut e, socket) = ready("disabled");
        let frame = json!({"channel":"orderUpdates","data":[{
            "order":limit("B", "90", "1", "1", "Gtc"),"status":"open"
        }]});
        message(&mut e, socket, 1900., &frame.to_string());
        prepared_now(&mut e);
        quote(&mut e, socket, "BTC", 2001. - age, 99., 101.);
        amend(&mut e, 85., None);
        let issued = prepared_now(&mut e);
        answer_order_status(&mut e, &order_status_read(&issued).expect("sizing"));
        let actions = prepared_now(&mut e);
        assert!(failed(&actions).is_none(), "{actions:?}");
        assert_eq!(
            exchange_writes(&actions),
            1,
            "fresh quote must send: {actions:?}"
        );
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Http(r) if kind(r) == "l2Book"))
        );
    }
}

#[test]
fn a_post_only_linked_entry_moved_through_the_market_is_a_typed_warning() {
    let (mut e, socket) = ready("disabled");
    let mut parent = limit("B", "90", "1", "1", "Alo");
    parent["children"] = json!([{"oid":10,"orderType":"Stop Market","triggerPx":"80"}]);
    resting(&mut e, socket, parent);
    amend_linked(&mut e, "9", 102.0, None);
    let output = fire_timers(&mut e);
    assert_eq!(exchange_writes(&output), 0);
    assert_linked_warning(&failed(&output).unwrap_or_else(|| panic!("{output:?}")));
}

#[test]
fn a_future_dated_quote_still_gets_the_on_demand_read() {
    let (mut e, socket) = ready("disabled");
    let frame = json!({"channel":"orderUpdates","data":[{"order":limit("B", "90", "1", "1", "Gtc"),"status":"open"}]});
    message(&mut e, socket, 1900.0, &frame.to_string());
    prepared_now(&mut e);
    // 1.5 s ahead of venue time: never fresh, however much headroom sizing asks for.
    quote(&mut e, socket, "BTC", 2001. + 1_500., 99., 101.);
    amend(&mut e, 85.0, None);
    let issued = fire_timers(&mut e);
    let read = order_status_read(&issued).expect("sizing read");
    answer_order_status(&mut e, &read);
    let output = fire_timers(&mut e);
    assert!(
        output
            .iter()
            .any(|a| matches!(a, Action::Http(r) if kind(r) == "l2Book")),
        "{output:?}"
    );
    assert_eq!(exchange_writes(&output), 0);
}

#[test]
fn a_fill_seen_after_admission_withdraws_the_linked_entry_modify_at_final_claim() {
    use safe_cex_engine::request_context::{HttpAction, Prepared};
    let (mut e, socket) = linked_entry();
    amend_linked(&mut e, "9", 85.0, None);
    let issued = prepared_now(&mut e);
    answer_linked_sizing(&mut e, &issued, "1");
    let (preparation, request) = e
        .drain_actions()
        .find_map(|a| match a {
            Action::ManagedHttp(a) => match *a {
                HttpAction::Prepare {
                    preparation,
                    request,
                    ..
                } if request.url.ends_with("/exchange") => Some((preparation, request)),
                _ => None,
            },
            _ => None,
        })
        .expect("admitted modify prepared");
    e.http_prepared(
        2001.0,
        preparation,
        Prepared {
            id: request.id.0,
            expires_at: None,
        },
    );
    let permit = e
        .drain_actions()
        .find_map(|a| match a {
            Action::ManagedHttp(a) => match *a {
                HttpAction::Bind { permit, .. } => Some(permit),
                _ => None,
            },
            _ => None,
        })
        .expect("bound");
    let partly = limit("B", "90", "1", "0.5", "Gtc");
    let frame = json!({"channel":"orderUpdates","data":[{"order":partly,"status":"open"}]});
    message(&mut e, socket, 2001.0, &frame.to_string());
    assert!(
        e.claim_http(2001.0, permit).is_err(),
        "a partly filled entry's children would no longer match"
    );
    let actions = prepared_now(&mut e);
    assert_eq!(exchange_writes(&actions), 0, "{actions:?}");
    assert_linked_warning(&failed(&actions).unwrap_or_else(|| panic!("{actions:?}")));
}

#[test]
fn a_released_amend_failure_keeps_the_closed_shape_of_its_order() {
    use safe_cex_engine::error::{AmendTarget, MarketClass};
    let expected = Some(AmendTarget::new(
        safe_cex_engine::model::OrderType::Limit,
        false,
        MarketClass::Perp,
    ));
    // A definite venue refusal of the released modify, then a lost reply.
    let (mut e, request) = boot_and_modify();
    reply(
        &mut e,
        &request,
        200,
        &statuses(json!([{"error":"Order has invalid price."}])),
    );
    let error = failed(&prepared_now(&mut e)).expect("refused");
    assert_eq!(error.amend_target, expected, "{error:?}");
    let (mut e, request) = boot_and_modify();
    e.handle(
        2400.0,
        Event::HttpFailed {
            request: request.id,
            error: "modify reply lost after dispatch",
        },
    );
    let error = failed(&prepared_now(&mut e)).expect("unknown");
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.amend_target, expected, "{error:?}");
}
