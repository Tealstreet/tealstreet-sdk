// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
//! Structured write failures preserve transport/native provenance and batch effects.
mod support;
use safe_cex_engine::model::{OrderStatus, PlaceOrderOpts};
use safe_cex_engine::{Action, Command, Event, Notice};
use support::*;
fn order(extra: &str) -> PlaceOrderOpts {
    serde_json::from_str(&format!(r#"{{"symbol":"BTCUSDT","type":"limit","side":"buy","price":90500.04,"amount":0.0021{extra}}}"#)).unwrap()
}

fn classified_failure(e: &mut TestEngine, command: u32) -> safe_cex_engine::VenueError {
    let actions: Vec<_> = safe_cex_engine::test_support::prepared_now(e)
        .into_iter()
        .collect();
    assert_eq!(
        actions
            .iter()
            .filter(|action| matches!(action,
        Action::Notice(Notice::CommandFailed { command: id, .. }) if *id == command))
            .count(),
        1,
        "one failure completion: {actions:?}"
    );
    assert!(!actions.iter().any(|action| matches!(action,
        Action::Notice(Notice::CommandDone { command: id, .. }) if *id == command)));
    actions
        .into_iter()
        .find_map(|action| match action {
            Action::Notice(Notice::CommandFailed { command: id, error }) if id == command => {
                Some(error)
            }
            _ => None,
        })
        .unwrap()
}
fn respond_status(
    e: &mut TestEngine,
    request: safe_cex_engine::RequestId,
    status: u16,
    body: &str,
) {
    e.handle(
        10.0,
        Event::HttpResponse {
            request,
            response: safe_cex_engine::Response {
                status,
                headers: "",
                body,
            },
        },
    );
}

#[test]
fn write_failures_classify_http_before_body_and_keep_native_diagnostics() {
    use safe_cex_engine::{ErrorKind, Outcome};
    for (status, kind, outcome) in [
        (401, ErrorKind::AuthInvalid, Outcome::Rejected),
        (403, ErrorKind::AuthPermission, Outcome::Rejected),
        (429, ErrorKind::RateLimited, Outcome::Unknown),
        (400, ErrorKind::Rejected, Outcome::Rejected),
        (408, ErrorKind::Timeout, Outcome::Unknown),
        (503, ErrorKind::VenueUnavailable, Outcome::Unknown),
    ] {
        let (mut e, _) = startup();
        e.handle(
            1.0,
            Event::Command(Command::PlaceOrders {
                command: 1001,
                orders: vec![order("")],
            }),
        );
        let request = requests(&mut e).remove(0);
        respond_status(
            &mut e,
            request.id,
            status,
            r#"{"code":"10007","msg":"Sign signature error"}"#,
        );
        let error = classified_failure(&mut e, 1001);
        assert_eq!(error.kind, Some(kind));
        assert_eq!(error.outcome, Some(outcome));
        // HTTP owns classification; captured native metadata never grants a resend.
        let unproven = matches!(status, 408 | 429) || status >= 500;
        if unproven {
            assert_eq!(
                error.message,
                "Bitunix couldn’t confirm this change.\nContext: The exchange reply didn’t confirm this change. Check your open orders before trying again."
            );
        } else {
            assert_eq!(error.message, "Sign signature error");
        }
        assert_eq!(error.venue_code.as_deref(), unproven.then_some("10007"));
        if unproven {
            assert_eq!(error.venue_message.as_deref(), Some("Sign signature error"));
        }
        assert!(
            !requests(&mut e)
                .iter()
                .any(|request| request.method == safe_cex_engine::Method::Post)
        );
    }
}

#[test]
fn write_transport_and_malformed_success_are_unknown_but_preflight_is_not_sent() {
    use safe_cex_engine::{ErrorKind, Outcome};
    let (mut e, _) = startup();
    let mut invalid = order("");
    invalid.amount = 0.0;
    e.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 1002,
            orders: vec![invalid],
        }),
    );
    let error = classified_failure(&mut e, 1002);
    assert_eq!(error.kind, Some(ErrorKind::InvalidInput));
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    for body in [
        None,
        Some(r#"{"code":0,"data":{"orderId":[]}}"#),
        Some(r#"{"code":null,"data":{}}"#),
        Some(r#"{"code":0}"#),
    ] {
        let (mut e, _) = startup();
        e.handle(
            1.0,
            Event::Command(Command::PlaceOrders {
                command: 1003,
                orders: vec![order("")],
            }),
        );
        let request = requests(&mut e).remove(0);
        if let Some(body) = body {
            respond_status(&mut e, request.id, 200, body);
        } else {
            e.handle(
                10.0,
                Event::HttpFailed {
                    request: request.id,
                    error: "response lost",
                },
            );
        }
        let error = classified_failure(&mut e, 1003);
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        assert_eq!(
            error.kind,
            Some(if body.is_none() {
                ErrorKind::Network
            } else {
                ErrorKind::Internal
            })
        );
        if body.is_none() {
            assert_eq!(
                error.message,
                "Bitunix couldn’t confirm this change.\nContext: response lost. We couldn’t confirm this change. Check your open orders before trying again."
            );
        }
    }
}

#[test]
fn batch_item_failures_complete_once_with_partials_and_do_not_block_independent_steps() {
    use safe_cex_engine::ErrorKind;
    let (mut e, _) = startup();
    e.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 1004,
            orders: (0..6).map(|_| order("")).collect(),
        }),
    );
    let first = requests(&mut e).remove(0);
    reply(
        &mut e,
        first.id,
        r#"{"code":0,"data":{"successList":[{"orderId":"accepted-first"},{"orderId":"accepted-2"},{"orderId":"accepted-3"},{"orderId":"accepted-4"}],"failureList":[{"errorCode":20003,"errorMsg":"Insufficient balance"}]}}"#,
    );
    let actions: Vec<_> = safe_cex_engine::test_support::prepared_now(&mut e)
        .into_iter()
        .collect();
    assert!(!actions.iter().any(|a| matches!(
        a,
        Action::Notice(Notice::CommandFailed { .. } | Notice::CommandDone { .. })
    )));
    let timer = actions
        .iter()
        .rev()
        .find_map(|action| match action {
            Action::SetTimer { timer, at_ms } if *at_ms == 1000.0 => Some(*timer),
            _ => None,
        })
        .unwrap();
    e.handle(1000.0, Event::TimerFired { timer });
    let second = requests(&mut e).remove(0);
    assert!(second.url.ends_with("place_order"));
    reply(
        &mut e,
        second.id,
        r#"{"code":0,"data":{"orderId":"accepted-later"}}"#,
    );
    let error = classified_failure(&mut e, 1004);
    assert_eq!(error.kind, Some(ErrorKind::Rejected));
    assert_eq!(error.outcome, None);
    assert_eq!(error.message, "Insufficient balance (20003)");
    assert_eq!(error.venue_code.as_deref(), Some("20003"));
    assert_eq!(error.venue_message.as_deref(), Some("Insufficient balance"));
    assert_eq!(
        error.partial.unwrap().order_ids,
        vec![
            "accepted-first",
            "accepted-2",
            "accepted-3",
            "accepted-4",
            "accepted-later"
        ]
    );
}

#[test]
// PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at packages/safe-cex/src/__tests__/reference/bitunix/bitunix.exchange.ts:2570-2608
fn an_unknown_batch_leg_ends_the_job_before_later_chunks() {
    use safe_cex_engine::Outcome;
    let (mut e, _) = startup();
    e.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 1005,
            orders: (0..6).map(|_| order("")).collect(),
        }),
    );
    let first = requests(&mut e).remove(0);
    reply(
        &mut e,
        first.id,
        r#"{"code":0,"data":{"successList":[{"orderId":"accepted"},{"orderId":"accepted-2"},{"orderId":"accepted-3"},{"orderId":"accepted-4"}],"failureList":[{"errorCode":10001,"errorMsg":"Network Error"}]}}"#,
    );
    // Native sent the next chunk; an uncertain leg now stops the job's writes.
    let error = classified_failure(&mut e, 1005);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert!(
        error.message.contains(
            "We couldn’t confirm this change. Check your open orders before trying again."
        )
    );
    assert_eq!(
        error.partial.unwrap().order_ids,
        vec!["accepted", "accepted-2", "accepted-3", "accepted-4"]
    );
    assert!(
        !requests(&mut e)
            .iter()
            .any(|r| r.url.ends_with("place_order"))
    );
}

fn mixed_cancel(
    ids: [&str; 2],
    failed_index: usize,
) -> (
    safe_cex_engine::VenueError,
    Vec<safe_cex_engine::log::LogEvent>,
) {
    use safe_cex_engine::Outcome;
    let (mut e, socket) = startup();
    for id in ["confirmed", "uncertain"] {
        event(
            &mut e,
            socket,
            &format!(
                r#"{{"ch":"order","data":{{"event":"CREATE","symbol":"BTCUSDT","orderId":"{id}","orderType":"LIMIT","side":"SELL","qty":"3","price":"100","dealAmount":"0"}}}}"#
            ),
        );
        assert_eq!(e.store().order(id).unwrap().status, OrderStatus::Open);
    }
    e.handle(
        101.0,
        Event::Command(Command::CancelOrders {
            command: 1013,
            ids: ids.iter().map(|id| (*id).into()).collect(),
        }),
    );
    let sent = requests(&mut e);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].url.ends_with("trade/cancel_orders"));
    let body: serde_json::Value = serde_json::from_str(sent[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(
        body["orderList"],
        serde_json::json!(ids.map(|id| serde_json::json!({"orderId": id})))
    );
    reply(
        &mut e,
        sent[0].id,
        r#"{"code":0,"data":{"successList":[{"orderId":"confirmed"}],"failureList":[{"orderId":"uncertain","errorCode":10001,"errorMsg":"Network Error"}]}}"#,
    );
    let actions = safe_cex_engine::test_support::prepared_now(&mut e);
    assert!(
        !actions.iter().any(|action| matches!(
            action,
            Action::Notice(Notice::CommandDone { command: 1013, .. })
        )),
        "unexpected action: {actions:?}"
    );
    for action in &actions {
        if let Action::Http(request) = action {
            assert_eq!(request.method, safe_cex_engine::Method::Get);
        }
    }
    let failures: Vec<_> = actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(Notice::CommandFailed {
                command: 1013,
                error,
            }) => Some(error),
            _ => None,
        })
        .collect();
    assert_eq!(failures.len(), 1, "one failure completion: {actions:?}");
    let error = failures[0];
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(
        e.store().order("confirmed").unwrap().status,
        OrderStatus::Canceled
    );
    assert_eq!(
        e.store().order("uncertain").unwrap().status,
        OrderStatus::Open
    );
    assert!(
        error
            .partial
            .as_ref()
            .is_none_or(|partial| partial.order_ids.is_empty()),
        "cancellation targets must not enter created-order evidence: {error:?}"
    );
    assert_eq!(
        serde_json::to_value(error).unwrap()["partial"],
        serde_json::json!({"orderIds": [], "total": 2, "failedIndex": failed_index})
    );
    assert!(
        requests(&mut e)
            .iter()
            .all(|request| request.method == safe_cex_engine::Method::Get)
    );
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::Network));
    assert_eq!(error.venue_code.as_deref(), Some("10001"));
    assert_eq!(error.venue_message.as_deref(), Some("Network Error"));
    let events = actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(Notice::Event(event)) => Some(event.clone()),
            _ => None,
        })
        .collect();
    (error.clone(), events)
}

#[test]
fn cancel_batch_with_an_unknown_row_journals_no_unconfirmed_cancellations() {
    let (error, _) = mixed_cancel(["confirmed", "uncertain"], 1);
    let rows = serde_json::to_value(error).unwrap()["elements"].clone();
    assert_eq!(
        rows[0],
        serde_json::json!({"index": 0, "status": "applied", "effect": "cancel", "targetOrderId": "confirmed"})
    );
    assert_eq!(rows[1]["index"], 1);
    assert_eq!(rows[1]["status"], "unknown");
    assert_eq!(rows[1]["error"]["venueCode"], "10001");
    assert_eq!(rows[1]["error"]["venueMessage"], "Network Error");
    assert_eq!(rows.as_array().unwrap().len(), 2);
}

#[test]
fn mixed_cancel_unknown_has_guidance_and_one_independent_diagnostic() {
    let (error, events) = mixed_cancel(["confirmed", "uncertain"], 1);
    let diagnostics: Vec<_> = events
        .iter()
        .filter(|event| event.code == "order.outcome_unknown")
        .collect();
    assert_eq!(
        (
            error.message.contains(
                "We couldn’t confirm this change. Check your open orders before trying again."
            ),
            diagnostics.len()
        ),
        (true, 1),
        "guidance and independent diagnostic: {error:?}, {events:?}"
    );
    assert_eq!(diagnostics[0].level, safe_cex_engine::Level::Warn);
    assert!(
        diagnostics[0]
            .fields
            .contains(&("command", "bitunix.1013".into()))
    );
}

#[test]
fn mixed_cancel_unknown_first_preserves_caller_index_and_journal_order() {
    let (error, _) = mixed_cancel(["uncertain", "confirmed"], 0);
    let rows = serde_json::to_value(error).unwrap()["elements"].clone();
    assert_eq!(rows[0]["index"], 0);
    assert_eq!(rows[0]["status"], "unknown");
    assert_eq!(
        rows[1],
        serde_json::json!({"index": 1, "status": "applied", "effect": "cancel", "targetOrderId": "confirmed"})
    );
}

#[test]
fn partial_cancel_is_effective_before_its_rejection_is_reported() {
    for ordinary in ["one", "one__tp"] {
        let (mut e, _) = startup();
        list_entry_unfilled(&mut e);
        e.handle(
            1.0,
            Event::Command(Command::CancelOrders {
                command: 1006,
                ids: vec![ordinary.into(), "protect__position-1__tp".into()],
            }),
        );
        let first = requests(&mut e).remove(0);
        reply(
            &mut e,
            first.id,
            r#"{"code":0,"data":{"successList":[{"orderId":"protect"}],"failureList":[]}}"#,
        );
        // A cancel of the entry itself goes out before the kept position leg is placed again;
        // an entry that is to be placed again waits until that leg is back.
        let calls = if ordinary == "one" {
            ["cancel", "place"]
        } else {
            ["place", "cancel"]
        };
        for call in calls {
            let write = (requests(&mut e).into_iter())
                .find(|request| request.method == safe_cex_engine::Method::Post)
                .expect("the next write");
            let answer = if call == "cancel" {
                assert!(write.url.ends_with("/trade/cancel_orders"), "{}", write.url);
                r#"{"code":20003,"msg":"Insufficient balance"}"#
            } else {
                assert!(
                    write.url.ends_with("/tpsl/position/place_order")
                        || write.url.ends_with("/tpsl/place_order"),
                    "{}",
                    write.url
                );
                r#"{"code":0,"data":{"orderId":"kept"}}"#
            };
            reply(&mut e, write.id, answer);
        }
        let actions = safe_cex_engine::test_support::prepared_now(&mut e);
        assert!(actions.iter().all(|action| !matches!(action, Action::Http(request)
            if request.url.ends_with("get_order_detail") || request.method == safe_cex_engine::Method::Post)));
        let error = actions
            .iter()
            .find_map(|action| match action {
                Action::Notice(Notice::CommandFailed {
                    command: 1006,
                    error,
                }) => Some(error),
                _ => None,
            })
            .expect("original ordinary cancel refusal");
        assert_eq!(error.outcome, None);
        assert_eq!(error.message, "Insufficient balance");
        assert_eq!(
            e.store().order("protect__position-1__tp").unwrap().status,
            OrderStatus::Canceled
        );
    }
}

#[test]
// PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at packages/safe-cex/src/__tests__/reference/bitunix/bitunix.exchange.ts:2061-2065
fn uncertain_amend_answer_never_enters_cancel_recreate_fallback() {
    use safe_cex_engine::Outcome;
    for status in [408, 503] {
        let (mut e, _) = startup();
        e.handle(
            1.0,
            Event::Command(Command::AmendOrder {
                command: 1007,
                id: "one__tp".into(),
                price: Some(79.0),
                amount: None,
            }),
        );
        let request = requests(&mut e).remove(0);
        respond_status(
            &mut e,
            request.id,
            status,
            r#"{"code":20003,"msg":"The order does not support this operation"}"#,
        );
        let actions: Vec<_> = safe_cex_engine::test_support::prepared_now(&mut e)
            .into_iter()
            .collect();
        // Only the reconcile's order census follows; no fallback write.
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.method != safe_cex_engine::Method::Get))
        );
        assert!(actions.iter().any(|a| matches!(a,Action::Notice(Notice::CommandFailed {command:1007,error}) if error.outcome==Some(Outcome::Unknown))));
    }
}

#[test]
fn after_failure_fallback_replacement_loss_is_an_unknown_write() {
    use safe_cex_engine::{ErrorKind, Outcome};
    let (mut e, _) = startup();
    e.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 1008,
            id: "one__tp".into(),
            price: Some(79.0),
            amount: None,
        }),
    );
    let request = requests(&mut e).remove(0);
    reply(
        &mut e,
        request.id,
        r#"{"code":20003,"msg":"The order does not support this operation"}"#,
    );
    let cancel = requests(&mut e).remove(0);
    reply(
        &mut e,
        cancel.id,
        r#"{"code":0,"data":{"successList":[{"orderId":"one"}],"failureList":[]}}"#,
    );
    let read = requests(&mut e).remove(0);
    reply(
        &mut e,
        read.id,
        r#"{"code":0,"data":{"symbol":"BTCUSDT","orderId":"one","qty":"3","tradeQty":"1","status":"CANCELED"}}"#,
    );
    let replacement = requests(&mut e).remove(0);
    assert_eq!(replacement.method, safe_cex_engine::Method::Post);
    e.handle(
        10.0,
        Event::HttpFailed {
            request: replacement.id,
            error: "replacement response lost",
        },
    );
    let error = classified_failure(&mut e, 1008);
    assert_eq!(error.kind, Some(ErrorKind::Rejected));
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_ne!(error.outcome, Some(Outcome::NotSent));
    assert_eq!(
        e.store().order("one").unwrap().status,
        OrderStatus::Canceled
    );
}

#[test]
fn incomplete_or_malformed_batch_ack_keeps_observed_ids_and_unknown_outcome() {
    use safe_cex_engine::Outcome;
    for data in [
        r#"{"successList":[{"orderId":"observed"}],"failureList":[]}"#,
        r#"{"successList":[{"orderId":"observed"}],"failureList":null}"#,
        r#"{"successList":[{"orderId":"observed"}],"failureList":{}}"#,
        r#"{"successList":[{"orderId":"observed"},{}],"failureList":[]}"#,
        r#"{"successList":[{"orderId":"observed","clientId":[]},{"orderId":"peer"}],"failureList":[]}"#,
        r#"{"successList":[{"orderId":"observed"},{"orderId":"  "}],"failureList":[]}"#,
        r#"{"successList":[{"orderId":"observed"},{"clientId":"\t"}],"failureList":[]}"#,
        r#"{"successList":[{"orderId":"observed"}],"failureList":[{"errorCode":"bad","errorMsg":"refused"}]}"#,
        r#"{"successList":[{"orderId":"observed"}],"failureList":[{"errorCode":null,"errorMsg":"refused"}]}"#,
        r#"{"successList":[{"orderId":"observed"},{"orderId":"observed"}],"failureList":[]}"#,
    ] {
        let (mut e, _) = startup();
        e.handle(
            1.0,
            Event::Command(Command::PlaceOrders {
                command: 1009,
                orders: vec![order(""), order("")],
            }),
        );
        let request = requests(&mut e).remove(0);
        reply(
            &mut e,
            request.id,
            &format!(r#"{{"code":0,"data":{data}}}"#),
        );
        let error = classified_failure(&mut e, 1009);
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        assert_eq!(
            error.partial.unwrap().order_ids,
            if data.contains("peer") {
                vec!["observed", "peer"]
            } else {
                vec!["observed"]
            }
        );
    }
}

#[test]
fn successful_single_ack_without_native_id_preserves_existing_client_identity_contract() {
    let (mut e, _) = startup();
    let mut options = order("");
    options.client_order_id = Some("ack-client".into());
    e.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 1010,
            orders: vec![options],
        }),
    );
    let request = requests(&mut e).remove(0);
    reply(&mut e, request.id, r#"{"code":0,"data":{}}"#);
    let actions: Vec<_> = safe_cex_engine::test_support::prepared_now(&mut e)
        .into_iter()
        .collect();
    assert!(actions.iter().any(|action| matches!(action,
        Action::Notice(Notice::CommandDone {command:1010,result}) if result==r#"["ack-client"]"#)));
    assert!(!actions.iter().any(|action| matches!(
        action,
        Action::Notice(Notice::CommandFailed { command: 1010, .. })
    )));
}

#[test]
// PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at packages/safe-cex/src/__tests__/reference/bitunix/bitunix.exchange.ts:1663-1729
fn malformed_cancel_peer_preserves_confirmed_cancellation_and_blocks_replacement() {
    use safe_cex_engine::Outcome;
    for data in [
        r#"{"successList":[{"orderId":"one"},{"orderId":[]}],"failureList":[]}"#,
        r#"{"successList":[{"orderId":"one"}],"failureList":[{"orderId":"other","errorCode":"bad"}]}"#,
    ] {
        let (mut e, _) = startup();
        list_entry_unfilled(&mut e);
        e.handle(
            1.0,
            Event::Command(Command::CancelOrders {
                command: 1011,
                ids: vec!["one__tp".into()],
            }),
        );
        let request = requests(&mut e).remove(0);
        reply(
            &mut e,
            request.id,
            &format!(r#"{{"code":0,"data":{data}}}"#),
        );
        let error = classified_failure(&mut e, 1011);
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        assert!(error.message.contains(
            "We couldn’t confirm this change. Check your open orders before trying again."
        ));
        assert_eq!(
            e.store().order("one").unwrap().status,
            OrderStatus::Canceled
        );
        assert!(
            requests(&mut e).is_empty(),
            "uncertain ACK must block reconciliation/replacement"
        );
    }
}

#[test]
fn undocumented_native_code_is_uncertain_even_with_an_empty_message() {
    use safe_cex_engine::{ErrorKind, Outcome};
    let (mut e, _) = startup();
    e.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 1012,
            orders: vec![order("")],
        }),
    );
    let request = requests(&mut e).remove(0);
    reply(&mut e, request.id, r#"{"code":99999,"msg":""}"#);
    let error = classified_failure(&mut e, 1012);
    assert_eq!(error.kind, Some(ErrorKind::VenueUnavailable));
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(
        error.message,
        "Bitunix couldn’t confirm this change.\nContext: We couldn’t confirm this change. Check your open orders before trying again."
    );
    assert_eq!(error.venue_code.as_deref(), Some("99999"));
}

/// A released 10007 at HTTP 200 grants one re-signed resend; when its signature is then
/// refused, the engine journal alone seals the placement Unknown and reports it exactly once.
#[test]
fn a_refused_resend_signature_after_a_signature_rejection_reports_unknown_once() {
    use safe_cex_engine::Outcome;
    use safe_cex_engine::test_support::{RefusingSigner, outcome_unknown_events};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    for refused in [false, true] {
        let (venue, inner, ids) = Options {
            key: Some("replay-key".into()),
            secret: Some("replay-secret".into()),
            ..Options::default()
        }
        .build();
        let refuse = Arc::new(AtomicBool::new(false));
        let mut e = safe_cex_engine::test_support::seeded_engine(venue);
        install(
            &mut e,
            Arc::new(RefusingSigner {
                inner,
                refuse: refuse.clone(),
            }),
            ids,
        );
        let (mut e, _) = startup_with_engine(e);
        e.handle(
            1.0,
            Event::Command(Command::PlaceOrders {
                command: 1013,
                orders: vec![order("")],
            }),
        );
        let first = requests(&mut e).remove(0);
        assert!(first.url.ends_with("/trade/place_order"), "{}", first.url);
        refuse.store(refused, Ordering::SeqCst);
        respond_status(
            &mut e,
            first.id,
            200,
            r#"{"code":10007,"msg":"Sign signature error"}"#,
        );
        let actions = safe_cex_engine::test_support::prepared_now(&mut e);
        let resends = actions
            .iter()
            .filter(|a| matches!(a, Action::Http(r) if r.url.ends_with("/trade/place_order")))
            .count();
        if !refused {
            // Control: the same answer grants and releases the one re-signed resend.
            assert_eq!(resends, 1, "{actions:?}");
            assert!(outcome_unknown_events(&actions).is_empty(), "{actions:?}");
            continue;
        }
        assert_eq!(resends, 0, "the resend was refused unsigned");
        let error = actions
            .iter()
            .find_map(|a| match a {
                Action::Notice(Notice::CommandFailed {
                    command: 1013,
                    error,
                }) => Some(error),
                _ => None,
            })
            .expect("one terminal");
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
        let events = outcome_unknown_events(&actions);
        assert_eq!(events.len(), 1, "{events:?}");
        let fields = &events[0].fields;
        assert!(
            fields.contains(&("request", first.id.0.to_string().into())),
            "{fields:?}"
        );
        assert!(fields.contains(&("status", 200u16.into())), "{fields:?}");
        let mut later = safe_cex_engine::test_support::prepared_actions(&mut e, 2_000.0);
        for (timer, at) in actions.iter().filter_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((*timer, at_ms.max(2_000.0))),
            _ => None,
        }) {
            e.handle(at, Event::TimerFired { timer });
            later.extend(safe_cex_engine::test_support::prepared_actions(&mut e, at));
        }
        assert!(
            outcome_unknown_events(&later).is_empty(),
            "reported exactly once: {later:?}"
        );
    }
}
