// Rule 5 (#3726): display pins follow the new copy; outcome and no-send guards remain.
//! Protective amendments use genuine preflight reads and physical signed writes.
mod support;
use safe_cex_engine::model::{OrderStatus, OrderType};
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Notice, Outcome, SocketId};
use safe_cex_venue_hyperliquid::Hyperliquid;
use serde_json::{Value, json};
use support::*;

fn order(kind: &str, trigger: &str, size: &str) -> Value {
    json!({"coin":"BTC","oid":9,"side":"A","limitPx":"70","triggerPx":trigger,
        "origSz":size,"sz":size,"reduceOnly":true,"orderType":kind,
        "children":[],"isTrigger":true,"isPositionTpsl":size=="0","cloid":"0x11111111111111111111111111111111"})
}
/// A sized stop that has partly filled: its edit still cancels first and can put it back. An untouched one places the
/// new stop first instead since TEAL-1158 (`stop_move.rs`).
fn part_filled_stop(kind: &str) -> Value {
    let mut row = order(kind, "80", "1");
    row["origSz"] = json!("2");
    row
}
fn setup(row: &Value) -> (Engine<Hyperliquid>, SocketId) {
    let (mut e, s) = ready("disabled");
    let frame =
        json!({"channel":"orderUpdates","data":[{"order":row,"status":"open"}]}).to_string();
    message(&mut e, s, 1500., &frame);
    prepared_now(&mut e);
    assert!(matches!(
        e.store().order("9").unwrap().kind,
        OrderType::StopLoss | OrderType::TakeProfit
    ));
    (e, s)
}
fn amend(e: &mut Engine<Hyperliquid>, price: f64, amount: Option<f64>) -> HttpRequest {
    e.handle(
        2000.,
        Event::Command(Command::AmendOrder {
            command: 90,
            id: "9".into(),
            price: Some(price),
            amount,
        }),
    );
    let a = prepared_now(e);
    assert!(
        !a.iter()
            .any(|a| matches!(a,Action::Http(r)if r.url.ends_with("/exchange")))
    );
    a.into_iter()
        .find_map(|a| match a {
            Action::Http(r) if kind(&r) == "orderStatus" => Some(r),
            _ => None,
        })
        .expect("owner-bound fresh sizing before any write")
}
fn size_reply(e: &mut Engine<Hyperliquid>, read: &HttpRequest, row: &Value) -> Vec<Action> {
    let text = json!({"status":"order","order":{"order":row,"status":"open"}}).to_string();
    reply(e, read, 200, &text);
    prepared_now(e)
}

#[test]
fn protective_capture_distinguishes_loading_positions_from_a_closed_position() {
    for loaded in [false, true] {
        let row = order("Stop Market", "80", "0");
        let (mut e, _) = setup(&row);
        let old = e.store().order("9").unwrap().clone();
        e.store_mut().reset_account();
        e.store_mut().upsert_order(old);
        e.store_mut().set_orders_loaded();
        if loaded {
            e.store_mut().set_positions(vec![]);
        }
        assert_eq!(e.store().loaded().positions, loaded);
        let read = amend(&mut e, 75., None);
        let actions = size_reply(&mut e, &read, &row);
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange"))),
            "{actions:?}"
        );
        let error = actions
            .iter()
            .find_map(|a| match a {
                Action::Notice(Notice::CommandFailed { command: 90, error }) => Some(error),
                _ => None,
            })
            .expect("visible refusal");
        assert_eq!(error.outcome, Some(Outcome::NotSent));
        let expected = if loaded {
            "position not loaded or already closed; order unchanged"
        } else {
            "positions still loading; try again"
        };
        assert!(error.message.contains(expected), "{loaded}: {error:?}");
        assert!(e.store().order("9").is_some());
    }
}
fn write(a: &[Action]) -> &HttpRequest {
    a.iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => Some(r),
            _ => None,
        })
        .expect("physical signed write")
}
fn action(r: &HttpRequest) -> Value {
    serde_json::from_str::<Value>(r.body.as_deref().unwrap()).unwrap()["action"].clone()
}
#[test]
fn same_kind_protection_uses_guarded_cancel_place_with_preserved_execution_semantics() {
    for (kind, old, target, tag) in [
        ("Stop Market", "80", 75., "sl"),
        ("Stop Limit", "80", 75., "sl"),
        ("Take Profit Market", "120", 125., "tp"),
        ("Take Profit Limit", "120", 125., "tp"),
    ] {
        for size in ["0", "1"] {
            // A whole stop places first: `stop_move.rs`.
            if tag == "sl" && size == "0" {
                continue;
            }
            let row = match tag {
                "sl" => part_filled_stop(kind),
                _ => order(kind, old, size),
            };
            let (mut e, _) = setup(&row);
            let read = amend(&mut e, target, None);
            let r = replace_after_read(&mut e, &read, &row);
            let sent = action(&r);
            assert_eq!(sent["type"], "order");
            assert!(sent.get("a").is_none(), "never use always_place");
            let wire = &sent["orders"][0];
            assert_eq!(wire["t"]["trigger"]["tpsl"], tag);
            assert_eq!(wire["t"]["trigger"]["isMarket"], !kind.ends_with("Limit"));
            assert_eq!(wire["t"]["trigger"]["triggerPx"], target.to_string());
            assert_eq!(wire["p"], "70");
            assert_eq!(wire["s"], size);
            assert_eq!(wire["r"], true);
            assert_ne!(wire["c"], row["cloid"]);
            assert!(e.store().order("9").is_none());
        }
    }
}

/// A refused move of a sized stop puts the same stop back: size, trigger, kind and ownership.
#[test]
fn a_sized_stop_is_put_back_exactly_after_a_refused_move() {
    const TAG: &str = "0x74736173";
    for (kind, tagged) in [
        ("Stop Market", true),
        ("Stop Market", false),
        ("Stop Limit", false),
        ("Take Profit Market", false),
    ] {
        let take_profit = kind.starts_with("Take");
        let (old, target) = if take_profit {
            ("120", 125.)
        } else {
            ("80", 75.)
        };
        let mut row = match take_profit {
            true => order(kind, old, "1"),
            false => part_filled_stop(kind),
        };
        if tagged {
            row["cloid"] = json!("0x74736173aaaaaaaaaaaaaaaaaaaaaaaa");
        }
        let (mut e, s) = setup(&row);
        // The move also resizes it, and a sized and a whole one appear: none changes what goes back.
        let total = if take_profit { 2. } else { 3. };
        let read = amend(&mut e, target, Some(total));
        let replacement = replace_after_read(&mut e, &read, &row);
        assert_eq!(action(&replacement)["orders"][0]["s"], "2");
        for (oid, size) in [(12, "0.5"), (13, "0")] {
            let mut other = order(kind, old, size);
            other["oid"] = json!(oid);
            other["cloid"] = json!(format!("0x{oid:032x}"));
            let frame = json!({"channel":"orderUpdates","data":[{"order":other,"status":"open"}]});
            message(&mut e, s, 2400., &frame.to_string());
        }
        let refused = r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Invalid TP/SL price."}]}}}"#;
        reply(&mut e, &replacement, 200, refused);
        let actions = prepared_now(&mut e);
        let actions = advance_packet_timers(&mut e, actions, 2800.);
        let restore = write(&actions);
        let sent = action(restore);
        assert_eq!(sent["grouping"], "na");
        let wire = &sent["orders"][0];
        assert_eq!((&wire["s"], &wire["p"]), (&json!("1"), &json!("70")));
        assert_eq!(wire["r"], true);
        let trigger = &wire["t"]["trigger"];
        assert_eq!(trigger["triggerPx"], old);
        assert_eq!(trigger["tpsl"], if take_profit { "tp" } else { "sl" });
        assert_eq!(trigger["isMarket"], !kind.ends_with("Limit"));
        assert_eq!(wire["c"].as_str().unwrap().starts_with(TAG), tagged);
        assert_ne!(wire["c"], row["cloid"]);
        let rests = r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":42}}]}}}"#;
        reply(&mut e, restore, 200, rests);
        let actions = prepared_now(&mut e);
        let failed = |a: &Action| match a {
            Action::Notice(Notice::CommandFailed { command: 90, error }) => Some(error.clone()),
            _ => None,
        };
        let errors: Vec<_> = actions.iter().filter_map(failed).collect();
        assert_eq!(errors.len(), 1);
        let restored = Some(safe_cex_engine::error::Protection::Restored);
        assert_eq!(errors[0].protection, restored);
        assert!(
            errors[0].message.contains("protection restored unchanged"),
            "{}",
            errors[0].message
        );
        assert!(errors[0].message.contains("Invalid TP/SL price"));
    }
}

/// The cancel found it already closed: it may have fired, so nothing is put back.
#[test]
fn a_sized_stop_already_closed_is_not_put_back() {
    let row = part_filled_stop("Stop Market");
    let (mut e, _) = setup(&row);
    let read = amend(&mut e, 75., None);
    let actions = size_reply(&mut e, &read, &row);
    let gone = r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":[{"error":"Order was never placed, already canceled, or filled."}]}}}"#;
    reply(&mut e, write(&actions), 200, gone);
    let actions = prepared_now(&mut e);
    let actions = advance_packet_timers(&mut e, actions, 2334.);
    let refused = r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Invalid TP/SL price."}]}}}"#;
    reply(&mut e, write(&actions), 200, refused);
    let actions = prepared_now(&mut e);
    let actions = advance_packet_timers(&mut e, actions, 2800.);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
    );
    let closed = |a: &Action| {
        matches!(a, Action::Notice(Notice::CommandFailed { command: 90, error })
        if error.message.contains("was already closed (filled or cancelled)")
            && error.protection == Some(safe_cex_engine::error::Protection::Unprotected))
    };
    assert!(actions.iter().any(closed), "{actions:?}");
}

#[test]
fn unproven_source_identity_refuses_before_any_write() {
    let row = order("Stop Market", "80", "1");
    let (mut e, _) = setup(&row);
    let read = amend(&mut e, 75., None);
    let mut foreign = row.clone();
    foreign["oid"] = json!(10);
    let a = size_reply(&mut e, &read, &foreign);
    assert!(
        !a.iter()
            .any(|a| matches!(a,Action::Http(r)if r.url.ends_with("/exchange"))),
        "foreign read cannot release a modification or cancel"
    );
    assert!(a.iter().any(|a|matches!(a,Action::Notice(Notice::CommandFailed{command:90,error})if error.outcome==Some(Outcome::NotSent))));
    assert_eq!(e.store().order("9").unwrap().status, OrderStatus::Open);
}

fn mark(e: &mut Engine<Hyperliquid>, socket: SocketId, at: f64, px: f64) {
    use base64::Engine as _;
    let raw = json!({"BTC":{"markPx":px.to_string()}}).to_string();
    let zipped = miniz_oxide::deflate::compress_to_vec(raw.as_bytes(), 6);
    let text=json!({"channel":"fastAssetCtxs","data":base64::engine::general_purpose::STANDARD.encode(zipped)}).to_string();
    message(e, socket, at, &text);
    assert_eq!(e.store().ticker("BTC-PERP").unwrap().mark, px);
}
fn replace_after_read(e: &mut Engine<Hyperliquid>, read: &HttpRequest, row: &Value) -> HttpRequest {
    let a = size_reply(e, read, row);
    let cancel = write(&a);
    let named = match row["cloid"].is_null() {
        true => "cancel",
        false => "cancelByCloid",
    };
    assert_eq!(action(cancel)["type"], named);
    reply(
        e,
        cancel,
        200,
        r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#,
    );
    let a = prepared_now(e);
    assert!(
        !a.iter()
            .any(|a| matches!(a,Action::Http(r)if r.url.ends_with("/info")))
    );
    let a = advance_packet_timers(e, a, 2334.);
    write(&a).clone()
}
fn fallback_place(e: &mut Engine<Hyperliquid>, row: &Value) -> HttpRequest {
    let read = amend(e, 75., None);
    replace_after_read(e, &read, row)
}

#[test]
fn definitive_fallback_refusal_restores_exact_original_once() {
    // Protective put-back kept per Sam's decision, SPLIT_PLAN_INVARIANT.md exception 2.
    for refusal in [
        "Order has invalid price.",
        "Invalid TP/SL price.",
        "Price must be divisible by tick size.",
        "Order price cannot be more than 80% away from the reference price",
    ] {
        let row = order("Take Profit Market", "120", "0");
        let (mut e, socket) = setup(&row);
        let replacement = fallback_place(&mut e, &row);
        assert_eq!(
            action(&replacement)["orders"][0]["t"]["trigger"]["tpsl"],
            "sl"
        );
        reply(
        &mut e,
        &replacement,
        200,
        &json!({"status":"ok","response":{"type":"order","data":{"statuses":[{"error":refusal}]}}}).to_string(),
    );
        let a = prepared_now(&mut e);
        assert!(
            !a.iter()
                .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 90, .. }))),
            "one caller terminal only after recovery"
        );
        let a = advance_packet_timers(&mut e, a, 2668.);
        let restore = write(&a);
        let restored = action(restore);
        assert_eq!(restored["type"], "order");
        assert_eq!(restored["grouping"], "positionTpsl");
        let restore_cloid = restored["orders"][0]["c"]
            .as_str()
            .expect("fresh put-back identity");
        assert_ne!(restored["orders"][0]["c"], row["cloid"]);
        assert_ne!(
            restored["orders"][0]["c"],
            action(&replacement)["orders"][0]["c"]
        );
        assert_eq!(restore_cloid.len(), 34);
        assert!(
            restore_cloid.starts_with("0x")
                && restore_cloid[2..].bytes().all(|b| b.is_ascii_hexdigit())
        );
        assert_eq!(
            restored["orders"][0],
            json!({"a":0,"b":false,"p":"70","s":"0","r":true,"t":{"trigger":{"isMarket":true,"triggerPx":"120","tpsl":"tp"}},"c":restore_cloid})
        );
        reply(
            &mut e,
            restore,
            200,
            r#"{"status":"ok","response":{"type":"order","data":{"statuses":["waitingForTrigger"]}}}"#,
        );
        let a = prepared_now(&mut e);
        let errors: Vec<_> = a
            .iter()
            .filter_map(|a| match a {
                Action::Notice(Notice::CommandFailed { command: 90, error }) => Some(error),
                _ => None,
            })
            .collect();
        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].protection,
            Some(safe_cex_engine::error::Protection::Restored)
        );
        let elements = errors[0].elements.as_ref().expect("recovery journal");
        assert_eq!(elements.len(), 3);
        use safe_cex_engine::write_plan::{AppliedEffect, ElementResult};
        assert!(matches!(&elements[0].result,
            ElementResult::Applied { effect: AppliedEffect::Cancel, target_order_id: Some(id), .. } if id == "9"));
        assert!(matches!(&elements[1].result,
            ElementResult::NotSent { error: Some(error) } if error.outcome == Some(Outcome::Rejected)));
        assert!(matches!(&elements[2].result,
            ElementResult::Applied { effect: AppliedEffect::PositionTrigger, position_key: Some(symbol), .. } if symbol == "BTC-PERP"));
        assert!(
            !a.iter()
                .any(|a| matches!(a,Action::Http(r)if r.url.ends_with("/exchange"))),
            "never restore twice"
        );
        let mut live = row.clone();
        live["oid"] = 42.into();
        live["cloid"] = restore_cloid.into();
        message(
            &mut e,
            socket,
            2669.,
            &json!({"channel":"orderUpdates","data":[{"order":live,"status":"open"}]}).to_string(),
        );
        let visible = e
            .store()
            .order("42")
            .expect("put-back publishes under its fresh identity");
        assert_eq!(visible.client_order_id.as_deref(), Some(restore_cloid));
        assert_eq!(visible.price, 120.);
        assert_eq!(visible.kind, OrderType::TakeProfit);
    }
}

/// TEAL-1182: Auto SL knows its own stop after a reload by its cloid's tag alone, so a put-back
/// keeps that tag, gives a trader's stop none, and never repeats the cancelled cloid.
#[test]
fn a_put_back_stop_keeps_the_ownership_its_client_id_carried() {
    const TAG: &str = "0x74736173";
    for (cloid, tagged) in [
        (json!("0x74736173aaaaaaaaaaaaaaaaaaaaaaaa"), true),
        (json!("0x11111111111111111111111111111111"), false),
        (Value::Null, false),
    ] {
        let mut row = order("Stop Market", "80", "0");
        row["cloid"] = cloid.clone();
        let (mut e, _) = setup(&row);
        // Only a whole stop given a size still cancels first and can be put back.
        let read = amend(&mut e, 75., Some(1.));
        let replacement = replace_after_read(&mut e, &read, &row);
        reply(
            &mut e,
            &replacement,
            200,
            r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Invalid TP/SL price."}]}}}"#,
        );
        let actions = prepared_now(&mut e);
        let actions = advance_packet_timers(&mut e, actions, 2668.);
        let restored = action(write(&actions))["orders"][0].clone();
        assert_eq!(restored["t"]["trigger"]["triggerPx"], "80");
        let put_back = restored["c"].as_str().unwrap();
        assert_eq!(put_back.starts_with(TAG), tagged, "{cloid}: {put_back}");
        assert_eq!(put_back.len(), 34);
        let lower_hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
        assert!(put_back[2..].bytes().all(lower_hex), "{put_back}");
        assert_ne!(restored["c"], cloid);
        assert_ne!(restored["c"], action(&replacement)["orders"][0]["c"]);
    }
}

fn check_restore_failure(case: &str, retry_after_seconds: Option<f64>) {
    for (row, noun) in [
        (order("Take Profit Market", "120", "0"), "take profit"),
        (part_filled_stop("Stop Market"), "stop"),
    ] {
        check_restore_failure_of(&row, noun, case, retry_after_seconds);
    }
}
fn check_restore_failure_of(row: &Value, noun: &str, case: &str, retry_after_seconds: Option<f64>) {
    let (mut e, _) = setup(row);
    let replacement = fallback_place(&mut e, row);
    reply(
        &mut e,
        &replacement,
        200,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Order has invalid price."}]}}}"#,
    );
    let a = prepared_now(&mut e);
    let a = advance_packet_timers(&mut e, a, 2668.);
    let restore = write(&a);
    if case == "unknown" {
        e.handle(
            2668.,
            Event::HttpFailed {
                request: restore.id,
                error: "transport reply lost",
            },
        );
    } else if case == "rate_limited" {
        let headers = retry_after_seconds
            .map(|seconds| format!("Retry-After: {seconds}"))
            .unwrap_or_default();
        let now = safe_cex_engine::test_support::dispatch_now(&e).max(1000.0);
        e.handle(
            now,
            Event::HttpResponse {
                request: restore.id,
                response: safe_cex_engine::Response {
                    status: 429,
                    headers: &headers,
                    body: "Too many requests",
                },
            },
        );
    } else {
        reply(
            &mut e,
            restore,
            200,
            r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Order has invalid size."}]}}}"#,
        );
    }
    let a = prepared_now(&mut e);
    let failure = a
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 90, error }) => Some(error),
            _ => None,
        })
        .expect("one visible restore terminal");
    if case == "refused" {
        assert_eq!(
            failure.protection,
            Some(safe_cex_engine::error::Protection::Unprotected)
        );
        assert!(failure.message.contains("protection could not be restored"));
        assert!(failure.message.contains("Add protection for this position"));
    } else {
        assert_eq!(failure.protection, None, "{case}");
        assert_eq!(failure.outcome, Some(Outcome::Unknown));
        assert!(
            failure.message.starts_with("Restoring your"),
            "{}",
            failure.message
        );
        let lost = format!("so your position may have no {noun}");
        assert_eq!(
            failure.message.matches(&lost).count(),
            1,
            "{}",
            failure.message
        );
        assert!(
            !failure.message.contains("protection could not be restored")
                && !failure.message.contains("Add protection for this position")
        );
    }
    assert_eq!(
        failure.kind,
        Some(if case == "rate_limited" {
            safe_cex_engine::ErrorKind::RateLimited
        } else {
            safe_cex_engine::ErrorKind::Rejected
        }),
        "a later put-back 429 must retain its cooldown kind"
    );
    assert_eq!(
        failure.retry_after_ms,
        retry_after_seconds.map(|seconds| seconds * 1000.0)
    );
    assert_eq!(
        a.iter()
            .filter(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 90, .. })))
            .count(),
        1
    );
    assert!(
        !a.iter()
            .any(|a| matches!(a,Action::Http(r)if r.url.ends_with("/exchange")))
    );
}
#[test]
fn definitive_restore_refusal_is_unprotected_without_retry() {
    check_restore_failure("refused", None);
}
#[test]
fn unknown_restore_is_uncertain_without_protection_or_retry() {
    check_restore_failure("unknown", None);
}
#[test]
fn rate_limited_restore_is_uncertain_without_protection_or_retry() {
    for retry_after_seconds in [None, Some(30.0)] {
        check_restore_failure("rate_limited", retry_after_seconds);
    }
}
#[test]
fn ambiguous_replacement_never_creates_a_second_protection() {
    let row = order("Take Profit Market", "120", "0");
    let (mut e, _) = setup(&row);
    let replacement = fallback_place(&mut e, &row);
    e.handle(
        2334.,
        Event::HttpFailed {
            request: replacement.id,
            error: "reply lost after send",
        },
    );
    let a = prepared_now(&mut e);
    assert!(a.iter().any(|a|matches!(a,Action::Notice(Notice::CommandFailed{command:90,error})if error.outcome==Some(Outcome::Unknown))));
    assert!(
        !a.iter()
            .any(|a| matches!(a,Action::Http(r)if r.url.ends_with("/exchange"))),
        "an unknown replacement must be reconciled, never restored/resubmitted"
    );
}
#[test]
fn held_cancel_checks_fresh_mark_and_source_fills_at_final_claim() {
    use safe_cex_engine::request_context::{HttpAction, Prepared};
    for case in ["crossed", "stale", "filled"] {
        let row = order("Take Profit Market", "120", "0");
        let (mut e, s) = setup(&row);
        let read = amend(&mut e, 75., None);
        let text = json!({"status":"order","order":{"order":row,"status":"open"}}).to_string();
        reply(&mut e, &read, 200, &text);
        let (preparation, r) = e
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
            .expect("genuine held cancel preparation");
        e.http_prepared(
            2000.,
            preparation,
            Prepared {
                id: r.id.0,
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
            .unwrap();
        let at = if case == "stale" { 6001. } else { 2500. };
        if case == "crossed" {
            mark(&mut e, s, at, 70.);
        }
        if case == "filled" {
            message(
                &mut e,
                s,
                at,
                &json!({"channel":"orderUpdates","data":[{"order":row,"status":"filled"}]})
                    .to_string(),
            );
        }
        assert!(
            e.claim_http(at, permit).is_err(),
            "{case} source/reference must prevent physical cancel"
        );
        let a = prepared_now(&mut e);
        assert!(
            !a.iter()
                .any(|a| matches!(a,Action::Http(r)if r.url.ends_with("/exchange")))
        );
        if case != "filled" {
            assert_eq!(e.store().order("9").unwrap().status, OrderStatus::Open);
        }
    }
}

#[test]
fn partial_fills_size_guarded_replacement_from_original_total_without_touching_siblings() {
    let mut row = order("Stop Limit", "80", "2");
    row["sz"] = json!("1");
    let (mut e, s) = setup(&row);
    let mut sibling = order("Take Profit Market", "120", "0");
    sibling["oid"] = json!(11);
    sibling["cloid"] = json!("0x22222222222222222222222222222222");
    message(
        &mut e,
        s,
        1600.,
        &json!({"channel":"orderUpdates","data":[{"order":sibling,"status":"open"}]}).to_string(),
    );
    let before = e.store().order("11").unwrap().clone();
    let read = amend(&mut e, 75., Some(1.5));
    let request = replace_after_read(&mut e, &read, &row);
    let r = &request;
    assert_eq!(action(r)["type"], "order");
    assert_eq!(
        action(r)["orders"][0]["s"],
        "0.5",
        "amended total minus the real filled amount"
    );
    reply(
        &mut e,
        r,
        200,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":12}}]}}}"#,
    );
    let a = prepared_now(&mut e);
    assert!(
        a.iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 90, .. })))
    );
    assert_eq!(e.store().order("11"), Some(&before));
    assert_eq!(e.store().order("12").unwrap().remaining, 0.5);
    assert!(e.store().order("9").is_none());
}
#[test]
fn amount_only_below_minimum_never_cancels_or_modifies_the_original() {
    for size in ["0", "1"] {
        let row = order("Stop Market", "80", size);
        let (mut e, _) = setup(&row);
        let read = amend(&mut e, 80., Some(0.01));
        let a = size_reply(&mut e, &read, &row);
        assert!(
            !a.iter()
                .any(|a| matches!(a,Action::Http(r)if r.url.ends_with("/exchange")))
        );
        assert!(a.iter().any(|a|matches!(a,Action::Notice(Notice::CommandFailed{command:90,error})if error.outcome==Some(Outcome::NotSent))));
        assert_eq!(e.store().order("9").unwrap().status, OrderStatus::Open);
    }
}
#[test]
fn partial_kind_conversion_puts_the_original_kind_back_when_refused() {
    let row = order("Take Profit Market", "120", "1");
    let (mut e, _) = setup(&row);
    let r = fallback_place(&mut e, &row);
    assert_eq!(action(&r)["orders"][0]["t"]["trigger"]["tpsl"], "sl");
    reply(
        &mut e,
        &r,
        200,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Invalid TP/SL price."}]}}}"#,
    );
    let a = prepared_now(&mut e);
    let a = advance_packet_timers(&mut e, a, 2668.);
    let restored = action(write(&a))["orders"][0].clone();
    assert_eq!(restored["t"]["trigger"]["tpsl"], "tp");
    assert_eq!(restored["t"]["trigger"]["triggerPx"], "120");
    assert_eq!(restored["s"], "1");
}

#[test]
fn a_closed_position_cannot_be_resurrected_by_restoring_an_obsolete_stop() {
    let row = order("Take Profit Market", "120", "0");
    let (mut e, s) = setup(&row);
    let replacement = fallback_place(&mut e, &row);
    message(
        &mut e,
        s,
        2400.,
        r#"{"channel":"clearinghouseState","data":{"user":"0x14791697260e4c9a71f18484c9f997b308e59325","dex":"","clearinghouseState":{"assetPositions":[],"marginSummary":{"accountValue":"1000","totalMarginUsed":"0"},"time":2400}}}"#,
    );
    assert!(
        e.store().positions().is_empty(),
        "genuine private state reports the position closed"
    );
    reply(
        &mut e,
        &replacement,
        200,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Order has invalid price."}]}}}"#,
    );
    let a = prepared_now(&mut e);
    let a = advance_packet_timers(&mut e, a, 2800.);
    assert!(
        !a.iter()
            .any(|a| matches!(a,Action::Http(r)if r.url.ends_with("/exchange"))),
        "never resurrect closed-position protection"
    );
}
#[test]
fn a_newer_protection_cannot_be_overwritten_by_restoring_the_old_one() {
    let row = order("Take Profit Market", "120", "0");
    let (mut e, s) = setup(&row);
    let replacement = fallback_place(&mut e, &row);
    let mut newer = order("Take Profit Market", "130", "0");
    newer["oid"] = json!(12);
    newer["cloid"] = json!("0x22222222222222222222222222222222");
    message(
        &mut e,
        s,
        2400.,
        &json!({"channel":"orderUpdates","data":[{"order":newer,"status":"open"}]}).to_string(),
    );
    let before = e.store().order("12").unwrap().clone();
    reply(
        &mut e,
        &replacement,
        200,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Order has invalid price."}]}}}"#,
    );
    let a = prepared_now(&mut e);
    let a = advance_packet_timers(&mut e, a, 2800.);
    assert!(
        !a.iter()
            .any(|a| matches!(a,Action::Http(r)if r.url.ends_with("/exchange"))),
        "newer protection wins over an obsolete restore"
    );
    assert_eq!(e.store().order("12"), Some(&before));
}

#[test]
fn held_restore_rechecks_position_newer_protection_and_fresh_original_trigger() {
    use safe_cex_engine::request_context::{HttpAction, Prepared};
    // "stale" left this refusal set (AGT-47 follow-up): a put-back whose mark went
    // stale is now released, because being protected beats the freshness gate. See
    // `stale_held_restore_is_released` in protective_mark_freshness.rs.
    // "crossed" left it too (AGT-47, Sam 2026-11-20): a put-back through the mark is
    // placed as-is and the venue fires it. See
    // `restore_through_the_mark_is_placed_as_is_for_tp_and_sl_long_and_short` below.
    for case in ["closed", "newer", "filled"] {
        let row = order("Take Profit Market", "120", "0");
        let (mut e, s) = setup(&row);
        let replacement = fallback_place(&mut e, &row);
        reply(
            &mut e,
            &replacement,
            200,
            r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Order has invalid price."}]}}}"#,
        );
        let (preparation, r) = e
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
            .expect("held one-shot restore");
        e.http_prepared(
            2668.,
            preparation,
            Prepared {
                id: r.id.0,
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
            .unwrap();
        let at = 2700.;
        match case {
            "closed" => message(
                &mut e,
                s,
                at,
                r#"{"channel":"clearinghouseState","data":{"user":"0x14791697260e4c9a71f18484c9f997b308e59325","dex":"","clearinghouseState":{"assetPositions":[],"marginSummary":{"accountValue":"1000","totalMarginUsed":"0"},"time":2700}}}"#,
            ),
            "newer" => {
                let mut newer = order("Take Profit Market", "130", "0");
                newer["oid"] = json!(12);
                newer["cloid"] = json!("0x22222222222222222222222222222222");
                message(
                    &mut e,
                    s,
                    at,
                    &json!({"channel":"orderUpdates","data":[{"order":newer,"status":"open"}]})
                        .to_string(),
                );
            }
            "filled" => message(
                &mut e,
                s,
                at,
                &json!({"channel":"orderUpdates","data":[{"order":row,"status":"filled"}]})
                    .to_string(),
            ),
            _ => {}
        }
        assert!(
            e.claim_http(at, permit).is_err(),
            "{case}: an obsolete restore must not be released"
        );
        let a = prepared_now(&mut e);
        assert!(
            !a.iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
        );
        assert!(
            a.iter()
                .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 90, .. }))),
            "{case}: visible terminal"
        );
    }
}

/// The original protection goes back unchanged even when the mark has already
/// crossed its trigger: the venue fires it, never a market close (AGT-47, Sam 2026-11-20).
#[test]
fn restore_through_the_mark_is_placed_as_is_for_tp_and_sl_long_and_short() {
    use safe_cex_engine::error::Protection;
    const SHORT: &str = r#"{"channel":"clearinghouseState","data":{"user":"0x14791697260e4c9a71f18484c9f997b308e59325","dex":"","clearinghouseState":{"assetPositions":[{"position":{"coin":"BTC","szi":"-2","entryPx":"100","positionValue":"200","unrealizedPnl":"0","liquidationPx":"150","marginUsed":"20","leverage":{"type":"cross","value":10}}}],"marginSummary":{"accountValue":"1000","totalMarginUsed":"20"},"time":1400}}}"#;
    // (position, kind, original trigger, tpsl, a valid edit target, mark through the trigger)
    for (short, kind, trigger, tag, target, through) in [
        (false, "Take Profit Market", "120", "tp", 125., 121.),
        (false, "Stop Market", "80", "sl", 75., 79.),
        (true, "Take Profit Market", "80", "tp", 75., 79.),
        (true, "Stop Market", "120", "sl", 125., 121.),
    ] {
        let case = format!("{} {tag}", if short { "short" } else { "long" });
        let mut row = order(kind, trigger, "0");
        if short {
            row["side"] = json!("B");
            row["limitPx"] = json!("130");
        }
        let (mut e, s) = ready("disabled");
        if short {
            message(&mut e, s, 1400., SHORT);
        }
        let frame =
            json!({"channel":"orderUpdates","data":[{"order":row,"status":"open"}]}).to_string();
        message(&mut e, s, 1500., &frame);
        prepared_now(&mut e);
        let read = amend(&mut e, target, (tag == "sl").then_some(1.));
        let replacement = replace_after_read(&mut e, &read, &row);
        reply(
            &mut e,
            &replacement,
            200,
            r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Order has invalid price."}]}}}"#,
        );
        let a = prepared_now(&mut e);
        mark(&mut e, s, 2_400., through);
        let a = advance_packet_timers(&mut e, a, 2_668.);
        let restore = write(&a).clone();
        let wire = &action(&restore)["orders"][0];
        assert_eq!(wire["t"]["trigger"]["triggerPx"], trigger, "{case}");
        assert_eq!(wire["t"]["trigger"]["tpsl"], tag, "{case}");
        assert_eq!(wire["b"], short, "{case}");
        reply(
            &mut e,
            &restore,
            200,
            r#"{"status":"ok","response":{"type":"order","data":{"statuses":["waitingForTrigger"]}}}"#,
        );
        let a = prepared_now(&mut e);
        let errors: Vec<_> = a
            .iter()
            .filter_map(|a| match a {
                Action::Notice(Notice::CommandFailed { command: 90, error }) => Some(error),
                _ => None,
            })
            .collect();
        assert_eq!(errors.len(), 1, "{case}");
        assert_eq!(errors[0].protection, Some(Protection::Restored), "{case}");
        assert!(
            !a.iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange"))),
            "{case}: no market close follows the put-back"
        );
    }
}

#[test]
fn a_partial_fill_after_cancel_binding_preserves_remaining_protection() {
    use safe_cex_engine::request_context::{HttpAction, Prepared};
    let row = order("Stop Limit", "80", "2");
    let (mut e, s) = setup(&row);
    let read = amend(&mut e, 75., None);
    reply(
        &mut e,
        &read,
        200,
        &json!({"status":"order","order":{"order":row,"status":"open"}}).to_string(),
    );
    let (preparation, r) = e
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
        .unwrap();
    e.http_prepared(
        2000.,
        preparation,
        Prepared {
            id: r.id.0,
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
        .unwrap();
    let mut filled = row.clone();
    filled["sz"] = json!("1");
    message(
        &mut e,
        s,
        2500.,
        &json!({"channel":"orderUpdates","data":[{"order":filled,"status":"open"}]}).to_string(),
    );
    let remaining = e.store().order("9").unwrap().clone();
    assert_eq!(remaining.remaining, 1.);
    assert!(
        e.claim_http(2500., permit).is_err(),
        "a new fill must veto the stale physical cancel"
    );
    prepared_now(&mut e);
    assert_eq!(e.store().order("9"), Some(&remaining));
}

#[test]
fn accepted_replacement_retains_price_in_both_stream_ack_orderings_without_losing_fills() {
    for early in [false, true] {
        let row = part_filled_stop("Stop Market");
        let (mut e, s) = setup(&row);
        let r = fallback_place(&mut e, &row);
        let mut current = order("Stop Market", "75", "1");
        current["oid"] = json!(12);
        current["sz"] = json!("0.6");
        current["cloid"] = action(&r)["orders"][0]["c"].clone();
        if early {
            message(
                &mut e,
                s,
                2400.,
                &json!({"channel":"orderUpdates","data":[{"order":current,"status":"open"}]})
                    .to_string(),
            );
        }
        reply(
            &mut e,
            &r,
            200,
            r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":12}}]}}}"#,
        );
        prepared_now(&mut e);
        if !early {
            message(
                &mut e,
                s,
                2400.,
                &json!({"channel":"orderUpdates","data":[{"order":current,"status":"open"}]})
                    .to_string(),
            );
        }
        let live = e.store().order("12").unwrap();
        assert_eq!(live.price, 75.);
        assert_eq!(live.filled, 0.4);
        assert_eq!(live.remaining, 0.6);
        assert_eq!(live.status, OrderStatus::Open);
    }
}

#[test]
fn review_3120_stream_before_ack_retains_accepted_trigger() {
    for full in [false, true] {
        let size = if full { "0" } else { "1" };
        let (kind, from, to) = match full {
            true => ("Take Profit Market", "120", "125"),
            false => ("Stop Market", "80", "75"),
        };
        let row = match full {
            true => order(kind, from, size),
            false => part_filled_stop(kind),
        };
        let (mut e, s) = setup(&row);
        let read = amend(&mut e, to.parse().unwrap(), None);
        let r = replace_after_read(&mut e, &read, &row);
        let mut early = order(kind, to, size);
        early["oid"] = json!(12);
        early["cloid"] = action(&r)["orders"][0]["c"].clone();
        message(
            &mut e,
            s,
            2400.,
            &json!({"channel":"orderUpdates","data":[{"order":early,"status":"open"}]}).to_string(),
        );
        let reply_body = if full {
            r#"{"status":"ok","response":{"type":"order","data":{"statuses":["waitingForTrigger"]}}}"#
        } else {
            r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":12}}]}}}"#
        };
        reply(&mut e, &r, 200, reply_body);
        prepared_now(&mut e);
        let to = to.parse::<f64>().unwrap();
        assert_eq!(e.store().order("12").unwrap().price, to);
        message(
            &mut e,
            s,
            2500.,
            &json!({"channel":"orderUpdates","data":[{"order":row,"status":"canceled"}]})
                .to_string(),
        );
        message(
            &mut e,
            s,
            2600.,
            &json!({"channel":"orderUpdates","data":[{"order":early,"status":"open"}]}).to_string(),
        );
        assert_eq!(
            e.store().order("12").unwrap().price,
            to,
            "accepted price must survive late original terminal and subsequent native stream"
        );
    }
}

#[test]
fn terminal_replacement_stream_before_ack_is_never_resurrected() {
    for terminal in ["filled", "canceled"] {
        for full in [false, true] {
            let size = if full { "0" } else { "1" };
            let (kind, from, to) = match full {
                true => ("Take Profit Market", "120", "125"),
                false => ("Stop Market", "80", "75"),
            };
            let row = match full {
                true => order(kind, from, size),
                false => part_filled_stop(kind),
            };
            let (mut e, s) = setup(&row);
            let read = amend(&mut e, to.parse().unwrap(), None);
            let r = replace_after_read(&mut e, &read, &row);
            let mut ended = order(kind, to, size);
            ended["oid"] = json!(12);
            ended["cloid"] = action(&r)["orders"][0]["c"].clone();
            message(
                &mut e,
                s,
                2400.,
                &json!({"channel":"orderUpdates","data":[{"order":ended,"status":terminal}]})
                    .to_string(),
            );
            let text = if full {
                r#"{"status":"ok","response":{"type":"order","data":{"statuses":["waitingForTrigger"]}}}"#
            } else {
                r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":12}}]}}}"#
            };
            reply(&mut e, &r, 200, text);
            let a = prepared_now(&mut e);
            assert!(
                e.store().order("12").is_none(),
                "{terminal}: later ACK must never undo the terminal stream"
            );
            assert!(
                !a.iter()
                    .any(|a| matches!(a,Action::Http(r)if r.url.ends_with("/exchange")))
            );
        }
    }
}

#[test]
fn final_cancel_veto_preserves_the_order_when_its_position_closed_after_sizing() {
    use safe_cex_engine::request_context::{HttpAction, Prepared};
    let row = order("Stop Market", "80", "1");
    let (mut e, s) = setup(&row);
    let read = amend(&mut e, 75., None);
    reply(
        &mut e,
        &read,
        200,
        &json!({"status":"order","order":{"order":row,"status":"open"}}).to_string(),
    );
    let (preparation, r) = e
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
        .unwrap();
    e.http_prepared(
        2000.,
        preparation,
        Prepared {
            id: r.id.0,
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
        .unwrap();
    message(
        &mut e,
        s,
        2100.,
        r#"{"channel":"clearinghouseState","data":{"user":"0x14791697260e4c9a71f18484c9f997b308e59325","dex":"","clearinghouseState":{"assetPositions":[],"marginSummary":{"accountValue":"1000","totalMarginUsed":"0"},"time":2100}}}"#,
    );
    assert!(e.store().positions().is_empty());
    assert!(e.claim_http(2100., permit).is_err());
    prepared_now(&mut e);
    assert_eq!(e.store().order("9").unwrap().status, OrderStatus::Open);
}

#[test]
fn dispatched_ambiguity_replacement_is_uncertain_without_restore_or_resend() {
    for (status, text) in [
        (429, "Too many requests"),
        (
            429,
            r#"{"status":"err","response":"User or API Wallet does not exist."}"#,
        ),
        (
            408,
            r#"{"status":"err","response":"User or API Wallet does not exist."}"#,
        ),
        (
            500,
            r#"{"status":"err","response":"User or API Wallet does not exist."}"#,
        ),
        (
            503,
            r#"{"status":"err","response":"User or API Wallet does not exist."}"#,
        ),
    ] {
        for size in ["0", "1"] {
            let row = order("Take Profit Market", "120", size);
            let (mut e, _) = setup(&row);
            let replacement = fallback_place(&mut e, &row);
            reply(&mut e, &replacement, status, text);
            let actions = prepared_now(&mut e);
            let failures: Vec<_> = actions
                .iter()
                .filter_map(|a| match a {
                    Action::Notice(Notice::CommandFailed { command: 90, error }) => Some(error),
                    _ => None,
                })
                .collect();
            assert_eq!(failures.len(), 1);
            let error = failures[0];
            assert_eq!(
                error.kind,
                Some(match status {
                    429 => safe_cex_engine::ErrorKind::RateLimited,
                    408 => safe_cex_engine::ErrorKind::Timeout,
                    _ => safe_cex_engine::ErrorKind::VenueUnavailable,
                })
            );
            assert_eq!(error.outcome, Some(Outcome::Unknown));
            assert_eq!(error.protection, None);
            assert!(
                error.message.contains(
                    "We couldn’t confirm this change. Check your open orders before trying again."
                ),
                "{}",
                error.message
            );
            assert!(
                !error.message.contains("replacement refused"),
                "{}",
                error.message
            );
            assert!(!error.message.contains("could not be restored"));
            assert!(
                !actions
                    .iter()
                    .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
            );
            assert_eq!(
                actions
                    .iter()
                    .filter(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. })))
                    .count(),
                1
            );
        }
    }
}

#[test]
fn released_cancel_keeps_replacement_and_restored_result_after_original_intent_expiry() {
    let row = order("Take Profit Market", "120", "0");
    let (mut e, _) = setup(&row);
    e.handle_command(
        2000.,
        Command::AmendOrder {
            command: 90,
            id: "9".into(),
            price: Some(75.),
            amount: None,
        },
        Some(10),
    )
    .unwrap();
    let actions = prepared_now(&mut e);
    let timer = actions
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == 2010. => Some(*timer),
            _ => None,
        })
        .expect("original caller intent timer");
    let read = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if kind(r) == "orderStatus" => Some(r),
            _ => None,
        })
        .unwrap();
    let actions = size_reply(&mut e, read, &row);
    let cancel = write(&actions).clone();
    assert_eq!(action(&cancel)["type"], "cancelByCloid");
    e.handle(2010., Event::TimerFired { timer });
    assert!(
        !prepared_now(&mut e)
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 90, .. })))
    );
    e.handle(2020., Event::HttpResponse {
        request: cancel.id,
        response: safe_cex_engine::Response { status: 200, headers: "", body:
            r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"# },
    });
    let actions = prepared_now(&mut e);
    let actions = advance_packet_timers(&mut e, actions, 2334.);
    let replacement = write(&actions);
    assert_eq!(
        action(replacement)["orders"][0]["t"]["trigger"]["triggerPx"],
        "75"
    );
    reply(
        &mut e,
        replacement,
        200,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Invalid TP/SL price."}]}}}"#,
    );
    let actions = prepared_now(&mut e);
    let actions = advance_packet_timers(&mut e, actions, 2668.);
    let restore = write(&actions);
    assert_eq!(
        action(restore)["orders"][0]["t"]["trigger"]["triggerPx"],
        "120"
    );
    reply(
        &mut e,
        restore,
        200,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":["waitingForTrigger"]}}}"#,
    );
    let actions = prepared_now(&mut e);
    let failures: Vec<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 90, error }) => Some(error),
            _ => None,
        })
        .collect();
    assert_eq!(failures.len(), 1);
    assert_eq!(
        failures[0].protection,
        Some(safe_cex_engine::error::Protection::Restored)
    );
    assert!(failures[0].message.contains("restored"));
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 90, .. })))
    );
}

#[test]
fn incomplete_trigger_linkage_evidence_refuses_before_cancellation() {
    for field in ["children", "isPositionTpsl"] {
        let mut row = order("Stop Market", "80", "1");
        let (mut e, _) = setup(&row);
        let read = amend(&mut e, 75., None);
        row.as_object_mut().unwrap().remove(field);
        let actions = size_reply(&mut e, &read, &row);
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange"))),
            "{field}: {actions:?}"
        );
        assert!(actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed { error, .. }) if error.message.contains("grouping"))), "{actions:?}");
        assert!(e.store().order("9").is_some());
    }
}

#[test]
fn late_linkage_warning_survives_a_successful_protective_put_back() {
    use safe_cex_engine::write_plan::{AppliedEffect, ElementResult};
    let row = order("Take Profit Market", "120", "0");
    let (mut e, socket) = setup(&row);
    let replacement = fallback_place(&mut e, &row);
    let mut linked = row.clone();
    linked["children"] = json!([{"oid":10}]);
    message(
        &mut e,
        socket,
        2335.,
        &json!({"channel":"orderUpdates","data":[{"order":linked,"status":"open"}]}).to_string(),
    );
    reply(
        &mut e,
        &replacement,
        200,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Invalid TP/SL price."}]}}}"#,
    );
    let actions = prepared_now(&mut e);
    let actions = advance_packet_timers(&mut e, actions, 2670.);
    let restore = write(&actions);
    let restore_cloid = action(restore)["orders"][0]["c"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        action(restore)["orders"][0]["t"]["trigger"]["triggerPx"],
        "120"
    );
    reply(
        &mut e,
        restore,
        200,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":["waitingForTrigger"]}}}"#,
    );
    let actions = prepared_now(&mut e);
    let error = actions
        .iter()
        .find_map(|action| match action {
            Action::Notice(Notice::CommandFailed { command: 90, error }) => Some(error),
            _ => None,
        })
        .expect("accepted put-back still warns about unknown attached protection");
    assert!(
        error
            .message
            .starts_with("Order placed after the requested change was declined."),
        "{error:?}"
    );
    assert!(
        error
            .message
            .contains("Attached protection could not be confirmed; check TP/SL."),
        "{error:?}"
    );
    assert_eq!(error.protection, None);
    let elements = &error
        .elements
        .as_ref()
        .expect("complete recovery journal")
        .0;
    assert!(
        matches!(elements.as_slice(), [cancel, refusal, restored]
        if matches!(cancel.result, ElementResult::Applied { effect: AppliedEffect::Cancel, .. })
        && matches!(refusal.result, ElementResult::NotSent { .. })
        && matches!(restored.result, ElementResult::Applied { effect: AppliedEffect::PositionTrigger, .. })),
        "{error:?}"
    );
    assert_eq!(
        elements[2].element.client_order_id.as_deref(),
        Some(restore_cloid.as_str())
    );
    assert!(!actions.iter().any(
        |action| matches!(action, Action::Http(request) if request.url.ends_with("/exchange"))
    ));
}

#[test]
fn an_amend_refusal_carries_the_closed_shape_of_its_order() {
    use safe_cex_engine::error::{AmendTarget, MarketClass};
    let row = order("Stop Market", "80", "1");
    let (mut e, _) = setup(&row);
    e.store_mut().set_positions(vec![]);
    let read = amend(&mut e, 75., None);
    let actions = size_reply(&mut e, &read, &row);
    let error = actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 90, error }) => Some(error),
            _ => None,
        })
        .expect("refused");
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert_eq!(
        error.amend_target,
        Some(AmendTarget::new(
            OrderType::StopLoss,
            true,
            MarketClass::Perp
        ))
    );
    let wire = serde_json::to_value(error).unwrap();
    assert_eq!(
        wire["amendTarget"],
        json!({"orderType":"stop_market","reduceOnly":true,"market":"perp"})
    );
}

#[test]
fn a_stop_entry_needs_no_closing_position_to_be_amended() {
    // A buy stop that opens or adds to a position, not reduce-only: neither flat nor an
    // existing long makes it "already closed" (TEALSTREET-NEXT-DZG variant).
    for flat in [false, true] {
        let mut row = order("Stop Market", "120", "1");
        row["side"] = "B".into();
        row["limitPx"] = "130".into();
        row["reduceOnly"] = false.into();
        let (mut e, _) = setup(&row);
        if flat {
            e.store_mut().set_positions(vec![]);
        }
        let read = amend(&mut e, 125., None);
        let replacement = replace_after_read(&mut e, &read, &row);
        let wire = &action(&replacement)["orders"][0];
        assert_eq!(wire["b"], true, "flat={flat}");
        assert_eq!(wire["r"], false, "flat={flat}");
        assert_eq!(wire["t"]["trigger"]["triggerPx"], "125", "flat={flat}");
        // A refused replacement loses an entry, not protection.
        reply(
            &mut e,
            &replacement,
            200,
            r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Order has invalid price."}]}}}"#,
        );
        let a = prepared_now(&mut e);
        let a = advance_packet_timers(&mut e, a, 2668.);
        let error = a
            .iter()
            .find_map(|a| match a {
                Action::Notice(Notice::CommandFailed { command: 90, error }) => Some(error),
                _ => None,
            })
            .unwrap_or_else(|| panic!("flat={flat}: {a:?}"));
        assert_eq!(error.protection, None, "flat={flat}: {error:?}");
        assert!(
            error
                .message
                .contains("order was cancelled and its replacement was declined"),
            "flat={flat}: {}",
            error.message
        );
    }
}
