// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
//! Outbound payloads follow bitunix.com/api-docs/futures/trade and tp_sl.
mod support;
use safe_cex_engine::model::{OrderStatus, PlaceOrderOpts};
use safe_cex_engine::{Action, Command, Event, Notice};
use support::*;

const ENGINE_UNKNOWN_TEXT: &str =
    "We couldn’t confirm this change. Check your open orders before trying again.";

fn assert_unknown_notice(actions: &[Action], command: u32, placed: &[&str]) {
    let failures: Vec<_> = actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(Notice::CommandFailed { command: id, error }) if *id == command => {
                Some(error)
            }
            _ => None,
        })
        .collect();
    assert_eq!(failures.len(), 1, "one journal terminal");
    let error = failures[0];
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert!(
        error.message.contains("The exchange reply didn’t confirm this change. Check your open orders before trying again.") || error.message.contains(ENGINE_UNKNOWN_TEXT),
        "{}",
        error.message
    );
    let ids = error
        .partial
        .as_ref()
        .map(|p| p.order_ids.iter().map(String::as_str).collect::<Vec<_>>())
        .unwrap_or_default();
    assert_eq!(ids, placed);
    assert!(!actions.iter().any(
        |a| matches!(a, Action::Notice(Notice::CommandDone { command: id, .. }) if *id == command)
    ));
}

fn assert_unknown_inventory(actions: &[Action], command: u32, expected: &[(&str, &str, &str)]) {
    let inventory: Vec<_> = actions
        .iter()
        .filter_map(|action| {
            let Action::Notice(Notice::Event(event)) = action else {
                return None;
            };
            if event.code != "command.unknown_inventory" {
                return None;
            }
            assert_eq!(event.level, safe_cex_engine::Level::Warn);
            assert!(event.message.contains(ENGINE_UNKNOWN_TEXT));
            assert!(event.fields.iter().any(|(key, value)| *key == "commandId"
                && *value == safe_cex_engine::Value::from(command)));
            let field = |name| {
                event
                    .fields
                    .iter()
                    .find(|(key, _)| *key == name)
                    .and_then(|(_, value)| value.as_str())
                    .unwrap_or("")
            };
            if field("scope") != "accepted" {
                assert!(!field("requestPath").is_empty());
            }
            let (kind, identity) = ["orderId", "clientOrderId", "targetOrderId"]
                .into_iter()
                .find_map(|key| (!field(key).is_empty()).then_some((key, field(key))))
                .unwrap_or(("", ""));
            Some((field("scope"), kind, identity))
        })
        .collect();
    assert_eq!(
        inventory, expected,
        "passive identity inventory, separate from the journal terminal"
    );
}

fn after_failure_actions(e: &mut TestEngine) -> Vec<Action> {
    safe_cex_engine::test_support::prepared_now(e)
        .into_iter()
        .collect()
}

fn after_failure_writes(actions: &[Action]) -> Vec<&safe_cex_engine::HttpRequest> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Http(request) if request.method == safe_cex_engine::Method::Post => {
                Some(request)
            }
            _ => None,
        })
        .collect()
}

// PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at packages/safe-cex/src/__tests__/reference/bitunix/bitunix.exchange.ts:2570-2608
fn unknown_chunk_stops(failure: &str, placed: &[&str]) {
    let (mut e, _) = startup();
    e.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 990,
            orders: (0..6)
                .map(|index| {
                    let mut row = order("");
                    row.client_order_id = Some(format!("after-failure-{index}"));
                    row
                })
                .collect(),
        }),
    );
    let actions = after_failure_actions(&mut e);
    let writes = after_failure_writes(&actions);
    assert_eq!(writes.len(), 1);
    let first = writes[0];
    assert!(first.url.ends_with("/batch_order"));
    let first_id = first.id;
    if failure == "transport" {
        e.handle(
            0.0,
            Event::HttpFailed {
                request: first_id,
                error: "lost batch response",
            },
        );
    } else {
        reply(&mut e, first_id, failure);
    }
    let actions = after_failure_actions(&mut e);
    assert!(after_failure_writes(&actions).is_empty());
    assert_unknown_notice(&actions, 990, placed);
    if !placed.is_empty() {
        assert!(actions.iter().any(|action| matches!(
            action,
            Action::Notice(Notice::CommandFailed { command: 990, error })
                if error.cause_code == Some(safe_cex_engine::ErrorCause::WriteDecodeUnproven)
        )));
    }
    if failure != "transport" && placed.is_empty() {
        assert_unknown_inventory(
            &actions,
            990,
            &[
                ("currentRequest", "clientOrderId", "after-failure-0"),
                ("currentRequest", "clientOrderId", "after-failure-1"),
                ("currentRequest", "clientOrderId", "after-failure-2"),
                ("currentRequest", "clientOrderId", "after-failure-3"),
                ("currentRequest", "clientOrderId", "after-failure-4"),
                ("withheld", "clientOrderId", "after-failure-5"),
            ],
        );
    }
}

#[test]
fn unknown_whole_batch_native_error_stops_without_resending() {
    unknown_chunk_stops(r#"{"code":20003,"msg":"Insufficient balance"}"#, &[]);
}

#[test]
fn unknown_batch_transport_loss_stops_without_resending() {
    unknown_chunk_stops("transport", &[]);
}

#[test]
fn unknown_batch_malformed_ack_stops_without_resending() {
    unknown_chunk_stops(r#"{"code":0,"data":{"successList":[{}]}}"#, &[]);
    for body in [
        r#"{"code":0,"data":{"successList":[{"orderId":"known"},{}]}}"#,
        r#"{"code":0,"data":{"successList":[{"orderId":"known"}]}}"#,
    ] {
        unknown_chunk_stops(body, &["known"]);
    }
}

#[test]
fn after_failure_single_row_chunk_stops_later_symbols() {
    let (mut e, _) = startup();
    let mut markets = e.store().markets().to_vec();
    let mut other = markets[0].clone();
    other.id = "ETHUSDT".into();
    other.symbol = "ETHUSDT".into();
    markets.push(other);
    e.store_mut().set_markets(markets);
    let mut second = order("");
    second.symbol = "ETHUSDT".into();
    e.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 991,
            orders: vec![order(""), second],
        }),
    );
    let actions = after_failure_actions(&mut e);
    let writes = after_failure_writes(&actions);
    assert_eq!(writes.len(), 1);
    assert!(writes[0].url.ends_with("/place_order"));
    reply(
        &mut e,
        writes[0].id,
        r#"{"code":20003,"msg":"Insufficient balance"}"#,
    );
    let actions = after_failure_actions(&mut e);
    assert!(after_failure_writes(&actions).is_empty());
    assert!(actions.iter().any(|a| matches!(
        a,
        Action::Notice(Notice::CommandFailed { command: 991, .. })
    )));
}

#[test]
fn after_failure_tpsl_stops_remaining_protection_and_ordinary_rows() {
    for amount in [0.0, 0.001] {
        let (mut e, _) = startup();
        let mut protection = order("");
        protection.kind = safe_cex_engine::model::OrderType::StopLoss;
        protection.price = Some(110000.0);
        protection.amount = amount;
        e.handle(
            1.0,
            Event::Command(Command::PlaceOrders {
                command: 992,
                orders: vec![protection, order("")],
            }),
        );
        let mut actions = after_failure_actions(&mut e);
        let mut reads = 0;
        while after_failure_writes(&actions).is_empty() {
            let pending: Vec<_> = actions
                .iter()
                .filter_map(|a| match a {
                    Action::Http(request) => Some((request.id, request.url.clone())),
                    _ => None,
                })
                .collect();
            assert!(!pending.is_empty(), "TP-SL preparation has pending reads");
            for (id, url) in pending {
                reads += 1;
                assert!(reads <= 6);
                let body = if url.contains("get_pending_positions") {
                    POSITIONS
                } else if url.contains("get_pending_orders") {
                    ORDERS
                } else {
                    TPSL
                };
                reply(&mut e, id, body);
            }
            actions = after_failure_actions(&mut e);
        }
        let writes = after_failure_writes(&actions);
        assert_eq!(writes.len(), 1);
        assert!(writes[0].url.contains("/tpsl/"));
        reply(
            &mut e,
            writes[0].id,
            r#"{"code":20003,"msg":"protection refused"}"#,
        );
        let actions = after_failure_actions(&mut e);
        assert!(after_failure_writes(&actions).is_empty());
        assert!(actions.iter().any(|a| matches!(
            a,
            Action::Notice(Notice::CommandFailed { command: 992, .. })
        )));
    }
}

#[test]
fn after_failure_cancel_request_loss_stops_kept_parent_rebuild() {
    let (mut e, _) = startup();
    list_entry_unfilled(&mut e);
    e.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 993,
            ids: vec!["one__tp".into()],
        }),
    );
    let actions = after_failure_actions(&mut e);
    let writes = after_failure_writes(&actions);
    assert_eq!(writes.len(), 1);
    e.handle(
        2.0,
        Event::HttpFailed {
            request: writes[0].id,
            error: "cancel response lost",
        },
    );
    let actions = after_failure_actions(&mut e);
    assert!(after_failure_writes(&actions).is_empty());
    assert!(actions.iter().any(|a| matches!(
        a,
        Action::Notice(Notice::CommandFailed { command: 993, .. })
    )));
}

#[test]
fn after_failure_resolved_cancel_refusal_does_not_rebuild_parent() {
    let (mut e, _) = startup();
    list_entry_unfilled(&mut e);
    e.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 997,
            ids: vec!["one__tp".into()],
        }),
    );
    let actions = after_failure_actions(&mut e);
    let writes = after_failure_writes(&actions);
    assert_eq!(writes.len(), 1);
    reply(
        &mut e,
        writes[0].id,
        r#"{"code":20003,"msg":"cancellation refused"}"#,
    );
    let actions = after_failure_actions(&mut e);
    assert!(after_failure_writes(&actions).is_empty());
    assert!(actions.iter().any(|action| matches!(
        action,
        Action::Notice(Notice::CommandFailed { command: 997, error })
            if error.outcome == Some(safe_cex_engine::Outcome::Rejected)
    )));
}

#[test]
// PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at packages/safe-cex/src/__tests__/reference/bitunix/bitunix.exchange.ts:2061-2065
fn unknown_unsupported_amend_http_503_stops_before_fallback() {
    for body in [
        r#"{"code":20003,"msg":"The order does not support this operation"}"#,
        r#"{"msg":"The order does not support this operation"}"#,
        r#"{"code":{},"msg":"The order does not support this operation"}"#,
    ] {
        let (mut e, _) = startup();
        e.handle(
            1.0,
            Event::Command(Command::AmendOrder {
                command: 998,
                id: "one__tp".into(),
                price: Some(79.0),
                amount: None,
            }),
        );
        let actions = after_failure_actions(&mut e);
        let writes = after_failure_writes(&actions);
        assert_eq!(writes.len(), 1);
        e.handle(
            0.0,
            Event::HttpResponse {
                request: writes[0].id,
                response: safe_cex_engine::Response {
                    status: 503,
                    headers: "",
                    body,
                },
            },
        );
        let actions = after_failure_actions(&mut e);
        assert!(after_failure_writes(&actions).is_empty());
        assert_unknown_notice(&actions, 998, &[]);
    }
}

#[test]
fn after_failure_fallback_replacement_refusal_ends_without_another_write() {
    let (mut e, _) = startup();
    let replacement = fallback_to_replacement(&mut e, 999);
    assert!(replacement.url.ends_with("/place_order"));
    reply(
        &mut e,
        replacement.id,
        r#"{"code":20003,"msg":"replacement refused"}"#,
    );
    let actions = after_failure_actions(&mut e);
    assert!(after_failure_writes(&actions).is_empty());
    let error = failed_text(&actions, 999);
    assert!(
        error.contains("Your BTCUSDT order was cancelled and its replacement was declined"),
        "{error}"
    );
    assert!(error.contains("replacement refused"), "{error}");
}

fn failed_text(actions: &[Action], failed: u32) -> String {
    actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command, error }) if *command == failed => {
                Some(error.legacy_text().to_string())
            }
            _ => None,
        })
        .expect("command failure")
}

#[test]
fn an_unconfirmed_replacement_names_the_cancelled_entry() {
    for lost in [true, false] {
        let (mut e, _) = startup();
        let request = fallback_to_replacement(&mut e, 1140).id;
        e.handle(
            0.0,
            if lost {
                Event::HttpFailed {
                    request,
                    error: "connection reset",
                }
            } else {
                Event::HttpResponse {
                    request,
                    response: safe_cex_engine::Response {
                        status: 503,
                        headers: "",
                        body: "",
                    },
                }
            },
        );
        let error = failed_text(&after_failure_actions(&mut e), 1140);
        assert!(
            error
                .contains("Your BTCUSDT order was cancelled, but its replacement wasn’t confirmed"),
            "{error}"
        );
        let checks = error.matches("Check your open orders").count();
        assert_eq!(checks, 1, "{error}");
    }
}

#[test]
fn a_leg_cancel_whose_replacement_is_refused_names_the_cancelled_entry() {
    let (mut e, _) = startup();
    let read = leg_cancel_to_fill_read(&mut e, 1141, "one__tp");
    reply(&mut e, read.id, &final_detail("PART_FILLED_CANCELED", "1"));
    let replacement = requests(&mut e).remove(0);
    assert!(replacement.url.ends_with("/place_order"));
    reply(
        &mut e,
        replacement.id,
        r#"{"code":20003,"msg":"Insufficient balance"}"#,
    );
    let error = failed_text(&after_failure_actions(&mut e), 1141);
    assert!(
        error.contains("Your BTCUSDT order was cancelled and its replacement was declined"),
        "{error}"
    );
}

#[test]
fn after_failure_unsupported_amend_enters_fallback_but_cancel_refusal_stops() {
    let (mut e, _) = startup();
    e.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 994,
            id: "one__tp".into(),
            price: Some(79.0),
            amount: None,
        }),
    );
    let actions = after_failure_actions(&mut e);
    let writes = after_failure_writes(&actions);
    assert_eq!(writes.len(), 1);
    reply(
        &mut e,
        writes[0].id,
        r#"{"code":20003,"msg":"The order does not support this operation"}"#,
    );
    let actions = after_failure_actions(&mut e);
    let writes = after_failure_writes(&actions);
    assert_eq!(
        writes.len(),
        1,
        "unsupported attached edit enters the TS fallback"
    );
    assert!(writes[0].url.ends_with("/cancel_orders"));
    reply(
        &mut e,
        writes[0].id,
        r#"{"code":10006,"msg":"request too frequently"}"#,
    );
    let actions = after_failure_actions(&mut e);
    assert!(after_failure_writes(&actions).is_empty());
    assert!(actions.iter().any(|a| matches!(
        a,
        Action::Notice(Notice::CommandFailed { command: 994, .. })
    )));
}

#[test]
fn cancellation_missing_from_store_errors_before_any_write_even_in_a_mixed_batch() {
    for mixed in [false, true] {
        let (mut e, _) = startup();
        assert!(e.store().loaded().orders);
        assert_eq!(e.store().order("one").unwrap().status, OrderStatus::Open);
        safe_cex_engine::test_support::prepared_now(&mut e)
            .into_iter()
            .for_each(drop);
        e.handle(
            2000.0,
            Event::Command(Command::CancelOrders {
                command: 991,
                ids: if mixed {
                    vec!["one".into(), "missing-native-order".into()]
                } else {
                    vec!["missing-native-order".into()]
                },
            }),
        );
        let actions: Vec<_> = safe_cex_engine::test_support::prepared_now(&mut e)
            .into_iter()
            .collect();
        assert!(
            !actions
                .iter()
                .any(|action| matches!(action, Action::Http(_))),
            "cancellation wrote before rejecting an unknown ID: {actions:?}"
        );
        assert!(
            actions.iter().any(|action| matches!(
                action,
                Action::Notice(Notice::CommandFailed { command: 991, error })
                    if error.legacy_text().contains("missing-native-order") && error.legacy_text().contains("isn’t among your open orders")
            )),
            "missing cancellation error: {actions:?}"
        );
        assert_eq!(e.store().order("one").unwrap().status, OrderStatus::Open);
    }
}

#[test]
fn an_empty_cancellation_list_remains_a_successful_noop() {
    let (mut e, _) = startup();
    safe_cex_engine::test_support::prepared_now(&mut e)
        .into_iter()
        .for_each(drop);
    e.handle(
        2000.0,
        Event::Command(Command::CancelOrders {
            command: 992,
            ids: vec![],
        }),
    );
    let actions: Vec<_> = safe_cex_engine::test_support::prepared_now(&mut e)
        .into_iter()
        .collect();
    assert!(
        !actions
            .iter()
            .any(|action| matches!(action, Action::Http(_)))
    );
    assert!(actions.iter().any(|action| matches!(
        action,
        Action::Notice(Notice::CommandDone { command: 992, result })
            if result == "[]"
    )));
    assert_eq!(e.store().order("one").unwrap().status, OrderStatus::Open);
}

#[test]
fn nonmultiple_lots_pin_fractional_sum() {
    assert_allocated_writes(
        250.0,
        100.0,
        0.001,
        &["66.667", "66.667", "66.666", "50"],
        250.0,
    );
}
#[test]
fn nonmultiple_lots_pin_integer_sum() {
    assert_allocated_writes(250.0, 100.0, 1.0, &["67", "67", "66", "50"], 250.0);
}
#[test]
fn nonmultiple_lots_pin_tenth_step_sum() {
    assert_allocated_writes(1.0, 0.3, 0.1, &["0.3", "0.2", "0.2", "0.2", "0.1"], 1.0);
}
#[test]
fn nonmultiple_lots_pin_quarter_step_sum() {
    assert_allocated_writes(0.75, 0.5, 0.25, &["0.25", "0.25", "0.25"], 0.75);
}

#[test]
fn invalid_later_split_prevents_every_earlier_plain_or_protection_write() {
    for protection in [false, true] {
        let (mut e, _) = startup();
        let mut markets = e.store().markets().to_vec();
        markets[0].precision.amount = 0.25;
        markets[0].limits.amount.min = 0.75;
        markets[0].limits.amount.max = 1.0;
        e.store_mut().set_markets(markets);
        let mut first = order("");
        first.amount = 0.75;
        if protection {
            first.kind = safe_cex_engine::model::OrderType::StopLoss;
        }
        let mut last = order("");
        last.amount = 1.25;
        e.handle(
            1.0,
            Event::Command(Command::PlaceOrders {
                command: 903,
                orders: vec![first, last],
            }),
        );
        let actions: Vec<_> = safe_cex_engine::test_support::prepared_now(&mut e)
            .into_iter()
            .collect();
        assert!(
            !actions
                .iter()
                .any(|action| matches!(action, Action::Http(_)))
        );
        assert!(actions.iter().any(|action| matches!(
            action,
            Action::Notice(Notice::CommandFailed { command: 903, .. })
        )));
        assert!(
            !e.store()
                .orders()
                .iter()
                .any(|row| row.status == OrderStatus::Creating)
        );
    }
}
fn order(extra: &str) -> PlaceOrderOpts {
    serde_json::from_str(&format!(r#"{{"symbol":"BTCUSDT","type":"limit","side":"buy","price":90500.04,"amount":0.0021{extra}}}"#)).unwrap()
}
fn done(e: &mut TestEngine, command: u32) -> Result<String, String> {
    safe_cex_engine::test_support::prepared_now(e)
        .into_iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandDone { command: c, result }) if c == command => {
                Some(Ok(result))
            }
            Action::Notice(Notice::CommandFailed { command: c, error }) if c == command => {
                Some(Err(error.legacy_text()))
            }
            _ => None,
        })
        .expect("command completion")
}
#[test]
fn unsupported_stp_on_final_batch_member_prevents_all_io() {
    for mode in ["EXPIRE_TAKER", "EXPIRE_MAKER", "EXPIRE_BOTH"] {
        let (mut e, _) = startup();
        e.handle(
            1.0,
            Event::Command(Command::PlaceOrders {
                command: 1,
                orders: vec![order(""), order(&format!(r#", "stpMode":"{mode}""#))],
            }),
        );
        let actions: Vec<_> = safe_cex_engine::test_support::prepared_now(&mut e)
            .into_iter()
            .collect();
        assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
        assert!(actions.iter().any(|a| matches!(
            a,
            Action::Notice(Notice::CommandFailed { command: 1, error })
                if error.legacy_text().contains("self-trade prevention")
        )));
        assert!(
            !e.store()
                .orders()
                .iter()
                .any(|o| o.status == OrderStatus::Creating)
        );
    }
}

#[test]
fn unsupported_bybit_controls_on_final_batch_member_prevent_all_io() {
    for control in [
        r#", "bybitBbo":{"sideType":"Queue","level":1}"#,
        r#", "bybitSlippageToleranceTicks":2"#,
    ] {
        let (mut e, _) = startup();
        e.handle(
            1.0,
            Event::Command(Command::PlaceOrders {
                command: 1,
                orders: vec![order(""), order(control)],
            }),
        );
        let actions: Vec<_> = safe_cex_engine::test_support::prepared_now(&mut e)
            .into_iter()
            .collect();
        assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 1, .. })))
        );
        assert!(
            !e.store()
                .orders()
                .iter()
                .any(|o| o.status == OrderStatus::Creating)
        );
    }
}

#[test]
fn native_client_id_is_verbatim_and_whole_batch_rejects_before_writes() {
    let (mut e, _) = startup();
    e.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![order(r#", "clientOrderId":"bare-client""#)],
        }),
    );
    assert!(
        e.store()
            .orders()
            .iter()
            .any(|o| o.status == OrderStatus::Creating)
    );
    let r = requests(&mut e).remove(0);
    let body = r.body.as_deref().unwrap();
    assert!(body.contains(r#""clientId":"bare-client""#));
    assert!(body.contains(r#""qty":"0.002""#));
    assert!(body.contains(r#""price":"90500""#));
    assert!(!body.contains("ts_bare"));
    reply(&mut e, r.id, r#"{"code":0,"data":{"orderId":"new"}}"#);
    assert_eq!(done(&mut e, 1).unwrap(), r#"["new"]"#);
    assert!(
        !e.store()
            .orders()
            .iter()
            .any(|o| o.status == OrderStatus::Creating)
    );
    e.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 2,
            orders: vec![
                order(r#", "clientOrderId":"duplicate""#),
                order(r#", "clientOrderId":"duplicate""#),
            ],
        }),
    );
    let actions: Vec<_> = safe_cex_engine::test_support::prepared_now(&mut e)
        .into_iter()
        .collect();
    assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. })))
    );
}
#[test]
fn chunks_at_five_with_one_second_cooldown_and_never_retries_unknown_writes() {
    let (mut e, _) = startup();
    e.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 3,
            orders: (0..6).map(|_| order("")).collect(),
        }),
    );
    let r = requests(&mut e).remove(0);
    assert!(r.url.ends_with("batch_order"));
    assert_eq!(r.body.as_ref().unwrap().matches("clientId").count(), 5);
    reply(
        &mut e,
        r.id,
        r#"{"code":0,"data":{"successList":[{"orderId":"1"},{"orderId":"2"},{"orderId":"3"},{"orderId":"4"},{"orderId":"5"}],"failureList":[]}}"#,
    );
    let actions: Vec<_> = safe_cex_engine::test_support::prepared_now(&mut e)
        .into_iter()
        .collect();
    assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
    let timer = actions
        .iter()
        .rev()
        .find_map(|a| {
            if let Action::SetTimer { timer, at_ms } = a {
                if *at_ms == 1000.0 { Some(*timer) } else { None }
            } else {
                None
            }
        })
        .unwrap();
    e.handle(1000.0, Event::TimerFired { timer });
    let r = requests(&mut e).remove(0);
    assert!(r.url.ends_with("place_order"));
    e.handle(
        1001.0,
        Event::HttpFailed {
            request: r.id,
            error: "response lost",
        },
    );
    let actions: Vec<_> = safe_cex_engine::test_support::prepared_now(&mut e)
        .into_iter()
        .collect();
    // Only the uncertain seal's order census follows; no further write.
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.method != safe_cex_engine::Method::Get))
    );
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. })))
    );
}
#[test]
fn native_amend_preserves_order_identity_and_attached_siblings() {
    let (mut e, _) = startup();
    e.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 4,
            id: "one__tp".into(),
            price: Some(79.04),
            amount: None,
        }),
    );
    let r = requests(&mut e).remove(0);
    assert!(r.url.ends_with("trade/modify_order"));
    let body = r.body.as_deref().unwrap();
    for field in [
        r#""orderId":"one""#,
        r#""tpPrice":"79""#,
        r#""slPrice":"110""#,
        r#""qty":"3""#,
    ] {
        assert!(body.contains(field), "{body}");
    }
    assert!(!body.contains("clientId"));
    reply(
        &mut e,
        r.id,
        r#"{"code":0,"data":{"orderId":"replacement"}}"#,
    );
    assert_eq!(done(&mut e, 4).unwrap(), r#"["replacement__tp"]"#);
}
#[test]
fn standalone_tpsl_amend_uses_raw_id_and_preserves_sibling() {
    let (mut e, socket) = startup();
    event(&mut e, socket, TPSL_SIZED);
    e.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 5,
            id: "protect__position-1__sl".into(),
            price: Some(100100.04),
            amount: None,
        }),
    );
    let r = requests(&mut e).remove(0);
    assert!(r.url.ends_with("tpsl/modify_order"));
    let b = r.body.as_deref().unwrap();
    for field in [
        r#""orderId":"protect""#,
        r#""slPrice":"100100""#,
        r#""tpPrice":"90000""#,
        r#""tpQty":"0.01""#,
        r#""slQty":"0.01""#,
    ] {
        assert!(b.contains(field), "{b}");
    }
}
#[test]
// PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at packages/safe-cex/src/__tests__/reference/bitunix/bitunix.exchange.ts:1663-1729
fn cancel_failure_restores_open_status_without_replacing_parent() {
    let (mut e, _) = startup();
    list_entry_unfilled(&mut e);
    e.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 6,
            ids: vec!["one__tp".into()],
        }),
    );
    let r = requests(&mut e).remove(0);
    assert!(r.url.ends_with("trade/cancel_orders"));
    assert_eq!(
        e.store().order("one").unwrap().status,
        OrderStatus::Canceling
    );
    reply(
        &mut e,
        r.id,
        r#"{"code":10006,"msg":"request too frequently"}"#,
    );
    assert!(done(&mut e, 6).is_err());
    assert_eq!(e.store().order("one").unwrap().status, OrderStatus::Open);
}
#[test]
fn rejected_settings_write_never_changes_settings() {
    let (mut e, _) = startup();
    e.handle(
        1.0,
        Event::Command(Command::SetLeverage {
            command: 7,
            symbol: "BTCUSDT".into(),
            leverage: 30.0,
            side: None,
        }),
    );
    let r = requests(&mut e).remove(0);
    reply(&mut e, r.id, r#"{"code":20003,"msg":"rejected"}"#);
    assert!(done(&mut e, 7).is_err());
    assert_eq!(e.store().setting("BTCUSDT").unwrap().leverage, 20.0);
}

#[test]
// PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at packages/safe-cex/src/__tests__/reference/bitunix/bitunix.exchange.ts:1663-1729
fn cancel_item_failure_aborts_replacement_and_keeps_parent_open() {
    let (mut e, _) = startup();
    list_entry_unfilled(&mut e);
    e.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 8,
            ids: vec!["one__tp".into()],
        }),
    );
    let r = requests(&mut e).remove(0);
    reply(
        &mut e,
        r.id,
        r#"{"code":0,"data":{"successList":[],"failureList":[{"orderId":"one","errorMsg":"cancel rejected"}]}}"#,
    );
    let actions: Vec<_> = safe_cex_engine::test_support::prepared_now(&mut e)
        .into_iter()
        .collect();
    // Only the uncertain seal's order census follows; no further write.
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.method != safe_cex_engine::Method::Get))
    );
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. })))
    );
    assert_eq!(e.store().order("one").unwrap().status, OrderStatus::Open);
}
#[test]
fn native_amend_accepts_limit_protection_and_targeted_standalone_leg() {
    let (mut e, s) = startup();
    event(
        &mut e,
        s,
        // Both prices, as Bitunix never sends them, only set the state up: without one, the edit would read first.
        r#"{"ch":"order","data":{"event":"UPDATE","symbol":"BTCUSDT","orderId":"one","tpPrice":"80","slPrice":"110","tpOrderType":"LIMIT","tpOrderPrice":"79"}}"#,
    );
    safe_cex_engine::test_support::prepared_now(&mut e)
        .into_iter()
        .for_each(drop);
    e.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 9,
            id: "one__tp".into(),
            price: Some(80.0),
            amount: None,
        }),
    );
    let r = requests(&mut e).remove(0);
    assert!(
        r.body
            .as_deref()
            .unwrap()
            .contains(r#""tpOrderType":"LIMIT""#)
    );
    event(
        &mut e,
        s,
        r#"{"ch":"tpsl","data":{"event":"CREATE","symbol":"BTCUSDT","orderId":"second","positionId":"position-1","side":"Buy","type":"TPSL","tpPrice":"85000","tpQty":"0.01"}}"#,
    );
    safe_cex_engine::test_support::prepared_now(&mut e)
        .into_iter()
        .for_each(drop);
    e.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 10,
            id: "second".into(),
            price: Some(86000.0),
            amount: None,
        }),
    );
    let r = requests(&mut e).remove(0);
    let b = r.body.as_deref().unwrap();
    assert!(b.contains(r#""orderId":"second""#));
    assert!(b.contains(r#""tpPrice":"86000""#));
    // Live: a separate SL on the position was copied here and a second SL appeared.
    assert!(!b.contains("slPrice"), "{b}");
}
#[test]
fn split_order_rejection_cannot_resend_already_accepted_chunks() {
    let (mut e, _) = startup();
    let mut o = order("");
    o.amount = 600.0;
    e.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 11,
            orders: vec![o],
        }),
    );
    let r = requests(&mut e).remove(0);
    assert!(r.url.ends_with("batch_order"));
    reply(
        &mut e,
        r.id,
        r#"{"code":0,"data":{"successList":[{"id":"1"},{"id":"2"},{"id":"3"},{"id":"4"},{"id":"5"}],"failureList":[]}}"#,
    );
    let timer = e
        .drain_actions()
        .rev()
        .find_map(|a| {
            if let Action::SetTimer { timer, at_ms } = a {
                if at_ms == 1000.0 { Some(timer) } else { None }
            } else {
                None
            }
        })
        .unwrap();
    e.handle(1000.0, Event::TimerFired { timer });
    let r = requests(&mut e).remove(0);
    assert!(r.url.ends_with("place_order"));
    reply(
        &mut e,
        r.id,
        r#"{"code":20003,"msg":"Position does not exist"}"#,
    );
    let actions: Vec<_> = safe_cex_engine::test_support::prepared_now(&mut e)
        .into_iter()
        .collect();
    assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. })))
    );
    assert!(
        !e.store()
            .orders()
            .iter()
            .any(|o| o.status == OrderStatus::Creating)
    );
}
#[test]
fn full_tpsl_without_credentials_completes_with_error() {
    let mut e = safe_cex_engine::test_support::seeded_engine(
        safe_cex_venue_bitunix::BitunixFutures::new(Default::default()),
    );
    let mut o = order("");
    o.kind = safe_cex_engine::model::OrderType::StopLoss;
    o.amount = 0.0;
    e.handle(
        0.0,
        Event::Command(Command::PlaceOrders {
            command: 12,
            orders: vec![o],
        }),
    );
    assert!(done(&mut e, 12).is_err());
}

#[test]
fn fallback_places_what_a_fill_during_its_cancel_left() {
    let (mut e, s) = startup();
    e.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 13,
            id: "one__tp".into(),
            price: Some(79.0),
            amount: None,
        }),
    );
    let r = requests(&mut e).remove(0);
    reply(
        &mut e,
        r.id,
        r#"{"code":20003,"msg":"The order does not support this operation"}"#,
    );
    let cancel = requests(&mut e).remove(0);
    assert!(cancel.url.ends_with("cancel_orders"));
    event(
        &mut e,
        s,
        r#"{"ch":"order","data":{"event":"UPDATE","symbol":"BTCUSDT","orderId":"one","side":"Sell","qty":"3","dealAmount":"2","averagePrice":"100"}}"#,
    );
    safe_cex_engine::test_support::prepared_now(&mut e)
        .into_iter()
        .for_each(drop);
    reply(
        &mut e,
        cancel.id,
        r#"{"code":0,"data":{"successList":[{"orderId":"one"}],"failureList":[]}}"#,
    );
    let read = requests(&mut e).remove(0);
    assert!(read.url.contains("get_order_detail"), "{}", read.url);
    reply(&mut e, read.id, &final_detail("CANCELED", "2"));
    let replacement = requests(&mut e).remove(0);
    assert!(replacement.url.ends_with("place_order"));
    let b = replacement.body.as_deref().unwrap();
    assert!(b.contains(r#""qty":"1""#));
    assert!(b.contains(r#""tpPrice":"79""#));
    assert!(b.contains(r#""slPrice":"110""#));
    assert!(!b.contains(r#""clientId":"web""#));
}
#[test]
// PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at packages/safe-cex/src/__tests__/reference/bitunix/bitunix.exchange.ts:1663-1729
fn incomplete_cancel_ack_never_places_replacement() {
    let (mut e, _) = startup();
    list_entry_unfilled(&mut e);
    e.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 14,
            ids: vec!["one__tp".into()],
        }),
    );
    let r = requests(&mut e).remove(0);
    reply(
        &mut e,
        r.id,
        r#"{"code":0,"data":{"successList":[],"failureList":[]}}"#,
    );
    let actions: Vec<_> = safe_cex_engine::test_support::prepared_now(&mut e)
        .into_iter()
        .collect();
    // Only the uncertain seal's order census follows; no further write.
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.method != safe_cex_engine::Method::Get))
    );
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. })))
    );
    assert_eq!(e.store().order("one").unwrap().status, OrderStatus::Open);
}
#[test]
// PARITY-EXCEPTION: an entry that loses every leg is placed again (TEAL-1183); TS leaves it cancelled at packages/safe-cex/src/__tests__/reference/bitunix/bitunix.exchange.ts:1784-1790
fn cancelling_every_leg_of_an_entry_places_it_again_without_them() {
    // A LIMIT-execution leg cannot be placed again, and here none has to be.
    for limit in [false, true] {
        let (mut e, socket) = startup();
        list_second_entry(&mut e, socket, r#""tpPrice":"120","slPrice":"80""#);
        if limit {
            event(
                &mut e,
                socket,
                // Both prices, as Bitunix never sends them, only set the state up: without one, the edit would read first.
                r#"{"ch":"order","data":{"event":"UPDATE","symbol":"BTCUSDT","orderId":"two","tpPrice":"120","slPrice":"80","tpOrderType":"LIMIT","tpOrderPrice":"121"}}"#,
            );
            after_failure_actions(&mut e);
        }
        let read = legs_cancel_to_fill_read(&mut e, 15, "two", &["two__tp", "two__sl"]);
        reply(&mut e, read.id, &second_unfilled());
        let actions = after_failure_actions(&mut e);
        // Nothing is said before Bitunix has taken the order.
        assert!(no_stop_warnings(&actions).is_empty());
        let place = after_failure_writes(&actions)[0].clone();
        assert!(place.url.ends_with("/place_order"));
        let mut body: serde_json::Value =
            serde_json::from_str(place.body.as_deref().unwrap()).unwrap();
        body.as_object_mut().unwrap().remove("clientId");
        assert_eq!(
            body,
            serde_json::json!({
                "symbol": "BTCUSDT", "qty": "3", "price": "90", "side": "BUY",
                "tradeSide": "OPEN", "orderType": "LIMIT", "effect": "GTC", "reduceOnly": false
            })
        );
        reply(&mut e, place.id, r#"{"code":0,"data":{"orderId":"again"}}"#);
        let actions = after_failure_actions(&mut e);
        assert_eq!(
            no_stop_warnings(&actions),
            ["Your BTCUSDT order was placed again without a stop loss."]
        );
        assert!(actions.iter().any(|a| matches!(
            a,
            Action::Notice(Notice::CommandDone { command: 15, result }) if result == r#"["again"]"#
        )));
    }
}

fn no_stop_warnings(actions: &[Action]) -> Vec<String> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::Event(event)) if event.code == "order.without_stop" => {
                assert_eq!(event.level, safe_cex_engine::Level::Warn);
                Some(event.message.to_string())
            }
            _ => None,
        })
        .collect()
}

/// Cancels `legs` of the unfilled `entry`, up to the read of what filled.
fn legs_cancel_to_fill_read(
    e: &mut TestEngine,
    command: u32,
    entry: &str,
    legs: &[&str],
) -> safe_cex_engine::HttpRequest {
    e.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command,
            ids: legs.iter().map(|id| (*id).into()).collect(),
        }),
    );
    entry_cancel_to_fill_read(e, entry)
}
/// Answers the read of an entry only a private message listed, before it is changed (TEAL-1559).
fn answer_legs_read(e: &mut TestEngine, entry: &str, qty: &str, legs: &str) {
    let read = requests(e).remove(0);
    let wanted = format!("get_pending_orders?orderId={entry}&symbol=BTCUSDT");
    assert!(read.url.ends_with(&wanted), "{}", read.url);
    let row = format!(
        r#"{{"orderId":"{entry}","symbol":"BTCUSDT","qty":"{qty}","tradeQty":"0","price":"90","side":"BUY","orderType":"LIMIT","effect":"GTC","reduceOnly":false,"status":"NEW",{legs}}}"#
    );
    let list = format!(r#"{{"code":0,"data":{{"total":"1","orderList":[{row}]}}}}"#);
    reply(e, read.id, &list);
}
/// Answers the cancel of `entry` alone, up to the read of what filled.
fn entry_cancel_to_fill_read(e: &mut TestEngine, entry: &str) -> safe_cex_engine::HttpRequest {
    let cancel = parity_next_write(e);
    assert!(cancel.url.ends_with("/cancel_orders"), "{}", cancel.url);
    assert_eq!(
        cancel.body.as_deref().unwrap(),
        format!(r#"{{"symbol":"BTCUSDT","orderList":[{{"orderId":"{entry}"}}]}}"#)
    );
    reply(
        e,
        cancel.id,
        &format!(
            r#"{{"code":0,"data":{{"successList":[{{"orderId":"{entry}"}}],"failureList":[]}}}}"#
        ),
    );
    let read = requests(e).remove(0);
    assert!(
        read.url
            .contains(&format!("get_order_detail?orderId={entry}")),
        "{}",
        read.url
    );
    read
}
/// Lists another unfilled entry, with the legs given as its own fields.
fn list_second_entry(e: &mut TestEngine, socket: safe_cex_engine::SocketId, legs: &str) {
    event(
        e,
        socket,
        &format!(
            r#"{{"ch":"order","data":{{"event":"CREATE","symbol":"BTCUSDT","orderId":"two","side":"Buy","type":"LIMIT","qty":"3","price":"90","dealAmount":"0",{legs}}}}}"#
        ),
    );
    after_failure_actions(e);
}

/// The read of the second entry after its cancel. The fixture's first one had already filled 1.
fn second_unfilled() -> String {
    final_detail("CANCELED", "0").replace("\"one\"", "\"two\"")
}

/// An entry with one leg has nothing left once that leg goes, and still stays.
#[test]
fn cancelling_an_entrys_only_leg_keeps_the_entry() {
    for (field, leg, warned) in [
        (r#""slPrice":"80""#, "two__sl", true),
        (r#""tpPrice":"120""#, "two__tp", false),
    ] {
        let (mut e, socket) = startup();
        list_second_entry(&mut e, socket, field);
        let cancel = Command::CancelOrders {
            command: 1130,
            ids: vec![leg.into()],
        };
        e.handle(1.0, Event::Command(cancel));
        answer_legs_read(&mut e, "two", "3", field);
        let read = entry_cancel_to_fill_read(&mut e, "two");
        reply(&mut e, read.id, &second_unfilled());
        let place = parity_next_write(&mut e);
        assert!(place.url.ends_with("/place_order"));
        let body = place.body.as_deref().unwrap();
        assert!(body.contains(r#""price":"90""#) && body.contains(r#""side":"BUY""#));
        assert!(
            !body.contains("tpPrice") && !body.contains("slPrice"),
            "{body}"
        );
        reply(&mut e, place.id, r#"{"code":0,"data":{"orderId":"again"}}"#);
        let actions = after_failure_actions(&mut e);
        assert_eq!(!no_stop_warnings(&actions).is_empty(), warned);
    }
}

/// Dropping the stop loss alone warns too; dropping the take profit alone does not.
#[test]
fn only_a_removed_stop_loss_is_warned_of() {
    for (leg, warned) in [("two__sl", true), ("two__tp", false)] {
        let (mut e, socket) = startup();
        list_second_entry(&mut e, socket, r#""tpPrice":"120","slPrice":"80""#);
        let read = legs_cancel_to_fill_read(&mut e, 1131, "two", &[leg]);
        reply(&mut e, read.id, &second_unfilled());
        let place = parity_next_write(&mut e);
        reply(&mut e, place.id, r#"{"code":0,"data":{"orderId":"again"}}"#);
        let actions = after_failure_actions(&mut e);
        assert_eq!(!no_stop_warnings(&actions).is_empty(), warned, "{leg}");
    }
}

/// Every outcome of the fill read when both legs were cancelled.
#[test]
fn an_entry_that_lost_both_legs_reports_what_happened_to_it() {
    let (mut e, _) = startup();
    list_entry_unfilled(&mut e);
    let read = legs_cancel_to_fill_read(&mut e, 1132, "one", &["one__sl", "one__tp"]);
    let (body, warnings) = placed_rest(
        &mut e,
        1132,
        read,
        &final_detail("PART_FILLED_CANCELED", "1"),
    );
    assert_eq!(body["qty"], "2");
    assert!(body.get("slPrice").is_none() && body.get("tpPrice").is_none());
    assert_eq!(
        warnings,
        [
            "1 of 3 of your BTCUSDT order had filled before its stop loss and take profit were cancelled. That part still has its stop loss at 110 and take profit at 80; only the rest goes without the stop loss and take profit. Check your position."
        ]
    );
    for (status, filled, text) in [
        (
            "FILLED",
            "3",
            "Your BTCUSDT order filled before its stop loss and take profit were cancelled, so the stop loss and take profit are still active. Check your position.",
        ),
        (
            "PART_FILLED_CANCELED",
            "2.9",
            "2.9 of 3 of your BTCUSDT order had filled before its stop loss and take profit were cancelled. The remaining 0.1 was not placed again because Bitunix’s smallest order is 0.5. The filled part still has its stop loss at 110 and take profit at 80. Check your position.",
        ),
        (
            "EXPIRED",
            "0",
            "Bitunix ended your BTCUSDT order before its stop loss and take profit were cancelled, so nothing was placed again. Check your position before trying again.",
        ),
        (
            "NEW",
            "0",
            "Bitunix hasn’t finished cancelling your BTCUSDT order to remove its stop loss and take profit, so nothing was placed. The order may still be open. Check your open orders and position before trying again.",
        ),
    ] {
        let mut e = startup_with_minimum();
        list_entry_unfilled(&mut e);
        let read = legs_cancel_to_fill_read(&mut e, 1133, "one", &["one__sl", "one__tp"]);
        reply(&mut e, read.id, &final_detail(status, filled));
        assert_eq!(failed_without_write(&mut e, 1133), (text.into(), false));
    }
}

/// A `cancel stops` over two entries: each is cancelled only once the one before is back.
#[test]
fn entries_losing_their_stops_are_placed_again_one_at_a_time() {
    for refused in [false, true] {
        let (mut e, socket) = startup();
        list_entry_unfilled(&mut e);
        list_second_entry(&mut e, socket, r#""tpPrice":"120","slPrice":"80""#);
        let read = legs_cancel_to_fill_read(&mut e, 1134, "one", &["one__sl", "two__sl"]);
        reply(&mut e, read.id, &final_detail("PART_FILLED_CANCELED", "1"));
        let place = parity_next_write(&mut e);
        if refused {
            reply(
                &mut e,
                place.id,
                r#"{"code":20003,"msg":"Insufficient balance"}"#,
            );
            let (error, wrote) = failed_without_write(&mut e, 1134);
            assert!(error.contains("Insufficient balance"), "{error}");
            assert!(!wrote);
            for id in ["two", "two__sl", "two__tp"] {
                assert_eq!(e.store().order(id).unwrap().status, OrderStatus::Open);
            }
            continue;
        }
        reply(
            &mut e,
            place.id,
            r#"{"code":0,"data":{"orderId":"again-one"}}"#,
        );
        let read = entry_cancel_to_fill_read(&mut e, "two");
        reply(&mut e, read.id, &second_unfilled());
        let place = parity_next_write(&mut e);
        let body = place.body.as_deref().unwrap();
        assert!(body.contains(r#""tpPrice":"120""#) && !body.contains("slPrice"));
        reply(
            &mut e,
            place.id,
            r#"{"code":0,"data":{"orderId":"again-two"}}"#,
        );
        assert_eq!(done(&mut e, 1134).unwrap(), r#"["again-one","again-two"]"#);
    }
}

/// A leg cancelled together with its entry never brings the entry back.
#[test]
fn cancelling_an_entry_with_its_legs_places_nothing_again() {
    for ids in [
        vec!["one"],
        vec!["one", "one__sl", "one__tp"],
        vec!["one__sl", "one"],
    ] {
        let (mut e, _) = startup();
        list_entry_unfilled(&mut e);
        e.handle(
            1.0,
            Event::Command(Command::CancelOrders {
                command: 1135,
                ids: ids.iter().map(|id| (*id).into()).collect(),
            }),
        );
        let cancel = parity_next_write(&mut e);
        reply(
            &mut e,
            cancel.id,
            r#"{"code":0,"data":{"successList":[{"orderId":"one"}],"failureList":[]}}"#,
        );
        assert_eq!(done(&mut e, 1135).unwrap(), "[]", "{ids:?}");
    }
}

#[test]
fn malformed_or_stale_final_fill_totals_never_create_replacements() {
    for detail in [
        r#"{"symbol":"BTCUSDT","orderId":"one","qty":"3","status":"CANCELED"}"#,
        r#"{"symbol":"BTCUSDT","orderId":"one","qty":"3","tradeQty":"bad","status":"CANCELED"}"#,
        r#"{"symbol":"BTCUSDT","orderId":"one","qty":"3","tradeQty":"0","status":"CANCELED"}"#,
        r#"{"symbol":"BTCUSDT","orderId":"one","qty":"3","tradeQty":"1","status":"FILLED"}"#,
    ] {
        let (mut e, _) = startup();
        list_entry_unfilled(&mut e);
        e.handle(
            1.0,
            Event::Command(Command::CancelOrders {
                command: 16,
                ids: vec!["one__tp".into()],
            }),
        );
        let r = requests(&mut e).remove(0);
        reply(
            &mut e,
            r.id,
            r#"{"code":0,"data":{"successList":[{"orderId":"one"}],"failureList":[]}}"#,
        );
        let r = requests(&mut e).remove(0);
        reply(&mut e, r.id, &format!(r#"{{"code":0,"data":{detail}}}"#));
        assert!(
            !safe_cex_engine::test_support::prepared_now(&mut e)
                .into_iter()
                .any(|a| matches!(a, Action::Http(_)))
        );
    }
}
fn orders_refresh(
    e: &mut TestEngine,
    s: safe_cex_engine::SocketId,
    now: f64,
    pending: Option<(safe_cex_engine::TimerId, f64)>,
) {
    e.handle(
        now,
        Event::WsMessage {
            socket: s,
            text: r#"{"ch":"order","data":{"event":"UPDATE","symbol":"BTCUSDT","orderId":"one","dealAmount":"1"}}"#,
        },
    );
    let actions: Vec<_> = safe_cex_engine::test_support::prepared_now(e)
        .into_iter()
        .collect();
    let (timer, at) = actions
        .into_iter()
        .filter_map(|a| {
            if let Action::SetTimer { timer, at_ms } = a {
                if at_ms == now + 1000.0 {
                    Some((timer, at_ms))
                } else {
                    None
                }
            } else {
                None
            }
        })
        .chain(pending)
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .expect("new or previously armed order repair");
    // A command's earlier repair must not be postponed by this notification.
    e.handle(at, Event::TimerFired { timer });
    for r in requests(e) {
        reply(
            e,
            r.id,
            if r.url.contains("/tpsl/") {
                TPSL
            } else {
                ORDERS
            },
        );
    }
    safe_cex_engine::test_support::prepared_now(e)
        .into_iter()
        .for_each(drop);
}
#[test]
fn reconciliations_preserve_inflight_creating_and_canceling_rows() {
    let (mut e, s) = startup();
    e.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 17,
            orders: vec![order("")],
        }),
    );
    let write = requests(&mut e).remove(0);
    orders_refresh(&mut e, s, 100.0, None);
    assert!(
        e.store()
            .orders()
            .iter()
            .any(|o| o.status == OrderStatus::Creating)
    );
    e.handle(
        1101.0,
        Event::HttpFailed {
            request: write.id,
            error: "response lost",
        },
    );
    let pending = safe_cex_engine::test_support::prepared_now(&mut e)
        .into_iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if at_ms == 2101.0 => Some((timer, at_ms)),
            _ => None,
        });
    assert!(pending.is_some(), "failed write schedules an order repair");
    assert!(
        !e.store()
            .orders()
            .iter()
            .any(|o| o.status == OrderStatus::Creating)
    );
    e.handle(
        1200.0,
        Event::Command(Command::CancelOrders {
            command: 18,
            ids: vec!["one".into()],
        }),
    );
    let write = requests(&mut e).remove(0);
    orders_refresh(&mut e, s, 1300.0, pending);
    assert_eq!(
        e.store().order("one").unwrap().status,
        OrderStatus::Canceling
    );
    e.handle(
        2200.0,
        Event::HttpFailed {
            request: write.id,
            error: "response lost",
        },
    );
    assert_eq!(e.store().order("one").unwrap().status, OrderStatus::Open);
}

#[test]
fn app_stop_payload_with_trigger_equal_to_price_places_protection() {
    for (kind, field) in [
        (safe_cex_engine::model::OrderType::StopLoss, "slPrice"),
        (safe_cex_engine::model::OrderType::TakeProfit, "tpPrice"),
    ] {
        let (mut e, _) = startup();
        let mut o = order(r#","triggerPrice":100500"#);
        o.kind = kind;
        o.price = Some(100500.0);
        o.amount = 0.01;
        e.handle(
            1.0,
            Event::Command(Command::PlaceOrders {
                command: 940,
                orders: vec![o],
            }),
        );
        let write = requests(&mut e)
            .into_iter()
            .find(|r| r.url.ends_with("/api/v1/futures/tpsl/place_order"))
            .expect("protective trigger equal to price is placed from price");
        let body: serde_json::Value = serde_json::from_str(write.body.as_deref().unwrap()).unwrap();
        assert_eq!(body[field], "100500");
    }
    let (mut e, _) = startup();
    let mut o = order(r#","triggerPrice":90000"#);
    o.kind = safe_cex_engine::model::OrderType::StopLoss;
    e.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 941,
            orders: vec![o],
        }),
    );
    assert!(
        done(&mut e, 941).is_err(),
        "a distinct trigger stays rejected"
    );
}
#[test]
fn a_stale_tpsl_does_not_abort_cancel_all() {
    let (mut e, socket) = startup();
    e.handle(
        1.0,
        Event::Command(Command::CancelSymbolOrders {
            command: 8,
            symbol: "BTCUSDT".into(),
        }),
    );
    let mut sent = requests(&mut e);
    let mut failed = false;
    let mut stale_answered = false;
    let mut swept = false;
    while let Some(r) = sent.pop() {
        let body = if r.url.contains("/tpsl/get_history_orders?") {
            // The sweep found the stop gone: its history says how it ended (TEAL-1262).
            r#"{"code":0,"data":{"total":"1","orderList":[{"id":"protect","symbol":"BTCUSDT","status":"CANCELED"}]}}"#
                .to_owned()
        } else if r.url.contains("tpsl/cancel_order") {
            stale_answered = true;
            r#"{"code":20007,"msg":"Order not found. It may have been filled or canceled"}"#
                .to_owned()
        } else if r.url.contains("cancel_all_orders") {
            swept = true;
            r#"{"code":0,"data":null}"#.to_owned()
        } else {
            // Every remaining regular order is acknowledged by its ID.
            let sent: serde_json::Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
            let rows: Vec<_> = sent["orderList"]
                .as_array()
                .unwrap()
                .iter()
                .map(|o| serde_json::json!({"orderId": o["orderId"]}))
                .collect();
            serde_json::json!({"code":0,"data":{"successList":rows,"failureList":[]}}).to_string()
        };
        reply(&mut e, r.id, &body);
        let actions: Vec<_> = safe_cex_engine::test_support::prepared_now(&mut e)
            .into_iter()
            .collect();
        failed |= actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 8, .. })));
        sent.extend(actions.into_iter().filter_map(|a| match a {
            Action::Http(r)
                if r.method != safe_cex_engine::Method::Get
                    || r.url.contains("/tpsl/get_history_orders?") =>
            {
                Some(r)
            }
            _ => None,
        }));
    }
    assert!(stale_answered);
    assert!(swept, "the by-symbol cancel follows the row cancels");
    assert!(!failed);
    let stop = "protect__position-1__sl";
    assert_eq!(e.store().order(stop).unwrap().status, OrderStatus::Open);
    event(
        &mut e,
        socket,
        r#"{"ch":"tpsl","data":{"event":"UPDATE","symbol":"BTCUSDT","orderId":"protect","positionId":"position-1","status":"NEW","slPrice":"102000"}}"#,
    );
    assert_eq!(e.store().order(stop).unwrap().price, 102000.0);
}

#[test]
fn skipped_stale_protection_does_not_make_final_sweep_refusal_partial() {
    const REFUSED: &str = r#"{"code":20003,"msg":"Sweep refused"}"#;
    for (earlier_cancel, sweep_reply, status) in [
        (false, REFUSED, 200),
        (true, REFUSED, 200),
        (true, r#"{"code":503,"msg":"Temporarily unavailable"}"#, 503),
        (
            true,
            r#"{"code":0,"data":{"successList":[{"orderId":"protect"}],"failureList":[{"orderId":"protect","errorCode":20003}]}}"#,
            200,
        ),
        (
            true,
            r#"{"code":0,"data":{"failureList":[{"orderId":"protect","errorCode":20003},{"orderId":"protect","errorCode":20007}]}}"#,
            200,
        ),
        (
            true,
            r#"{"code":0,"data":{"orderId":"protect","errorCode":20003}}"#,
            200,
        ),
        (
            true,
            r#"[0,"Success",{"successList":[{"orderId":"protect"}]}]"#,
            200,
        ),
    ] {
        let (mut e, _) = startup();
        if !earlier_cancel {
            let rows = e
                .store()
                .orders()
                .iter()
                .filter(|row| row.id.starts_with("protect"))
                .cloned()
                .collect();
            e.store_mut().set_orders(rows);
        }
        let stop_index = e
            .store()
            .orders()
            .iter()
            .filter(|row| row.symbol == "BTCUSDT" && row.status == OrderStatus::Open)
            .position(|row| row.id == "protect__position-1__sl")
            .unwrap();
        e.handle(
            1.0,
            Event::Command(Command::CancelSymbolOrders {
                command: 81,
                symbol: "BTCUSDT".into(),
            }),
        );
        let mut regular_accepted = false;
        let mut failure = None;
        let mut sent = requests(&mut e);
        while let Some(request) = sent.pop() {
            let response = if request.url.ends_with("/tpsl/cancel_order") {
                r#"{"code":20007,"msg":"Order not found"}"#
            } else if request.url.ends_with("/trade/cancel_all_orders") {
                sweep_reply
            } else {
                assert!(request.url.ends_with("/trade/cancel_orders"));
                regular_accepted = true;
                r#"{"code":0,"data":{"successList":[{"orderId":"one"}],"failureList":[]}}"#
            };
            if status == 503 && request.url.ends_with("/trade/cancel_all_orders") {
                e.handle(
                    2.0,
                    Event::HttpResponse {
                        request: request.id,
                        response: safe_cex_engine::Response {
                            status,
                            headers: "",
                            body: response,
                        },
                    },
                );
            } else {
                reply(&mut e, request.id, response);
            }
            for action in safe_cex_engine::test_support::prepared_now(&mut e) {
                match action {
                    Action::Notice(Notice::CommandFailed { command: 81, error }) => {
                        failure = Some(error)
                    }
                    Action::Http(next) if next.method != safe_cex_engine::Method::Get => {
                        sent.push(next)
                    }
                    _ => {}
                }
            }
        }
        assert_eq!(regular_accepted, earlier_cancel);
        let error = failure.expect("refused final sweep");
        if sweep_reply != REFUSED {
            assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
            assert!(
                error
                    .partial
                    .iter()
                    .flat_map(|partial| &partial.order_ids)
                    .all(|id| !id.starts_with("protect"))
            );
            let elements = error.elements.expect("cancel outcomes");
            assert!(
                status == 503
                    || elements.iter().any(|row| row.element.index == stop_index
                        && matches!(
                            row.result,
                            safe_cex_engine::write_plan::ElementResult::Unknown { .. }
                        ))
            );
            let applied: Vec<_> = elements
                .iter()
                .filter_map(|row| match &row.result {
                    safe_cex_engine::write_plan::ElementResult::Applied {
                        target_order_id, ..
                    } => target_order_id.as_deref(),
                    _ => None,
                })
                .collect();
            assert!(applied.contains(&"one"), "{applied:?}");
            assert!(
                applied.iter().all(|id| !id.starts_with("protect")),
                "{applied:?}"
            );
            assert_eq!(
                e.store().order("protect__position-1__sl").unwrap().status,
                OrderStatus::Open
            );
            continue;
        }
        assert_eq!(error.venue_code.as_deref(), Some("20003"));
        assert_eq!(
            error.venue_message.as_ref().map(AsRef::as_ref),
            Some("Sweep refused")
        );
        assert_eq!(error.message, "Sweep refused");
        if earlier_cancel {
            assert_eq!(error.outcome, None, "{error:?}");
            assert_eq!(
                e.store().order("one").unwrap().status,
                OrderStatus::Canceled
            );
            assert!(
                error
                    .partial
                    .iter()
                    .all(|partial| partial.order_ids.is_empty())
            );
            assert!(error.elements.as_ref().unwrap().iter().any(|row| matches!(
                &row.result,
                safe_cex_engine::write_plan::ElementResult::Applied { target_order_id: Some(id), .. }
                    if id == "one"
            )));
        } else {
            assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
            assert!(error.partial.is_none(), "{error:?}");
        }
    }
}

#[test]
fn ordinary_cancel_refusal_stops_symbol_sweep() {
    let (mut e, _) = startup();
    let rows = e
        .store()
        .orders()
        .iter()
        .filter(|row| !row.id.starts_with("protect"))
        .cloned()
        .collect();
    e.store_mut().set_orders(rows);
    e.handle(
        1.0,
        Event::Command(Command::CancelSymbolOrders {
            command: 84,
            symbol: "BTCUSDT".into(),
        }),
    );
    let cancel = requests(&mut e).remove(0);
    assert!(cancel.url.ends_with("/trade/cancel_orders"));
    reply(
        &mut e,
        cancel.id,
        r#"{"code":20003,"msg":"cancellation refused"}"#,
    );
    let actions = after_failure_actions(&mut e);
    assert!(after_failure_writes(&actions).is_empty());
    assert!(actions.iter().any(|action| matches!(action,
        Action::Notice(Notice::CommandFailed { command: 84, error })
            if error.outcome == Some(safe_cex_engine::Outcome::Rejected)
    )));
    assert_eq!(e.store().order("one").unwrap().status, OrderStatus::Open);
}

#[test]
fn symbol_sweep_does_not_treat_no_data_error_text_as_an_ack() {
    for (status, body, outcome) in [
        (
            200,
            r#"{"code":20003,"msg":"Bitunix response has no data"}"#,
            safe_cex_engine::Outcome::Rejected,
        ),
        (
            503,
            r#"{"code":20003,"msg":"Bitunix response has no data"}"#,
            safe_cex_engine::Outcome::Unknown,
        ),
    ] {
        let (mut e, _) = startup();
        e.store_mut().set_orders(Vec::new());
        e.handle(
            1.0,
            Event::Command(Command::CancelSymbolOrders {
                command: 83,
                symbol: "BTCUSDT".into(),
            }),
        );
        let sweep = requests(&mut e).remove(0);
        assert!(sweep.url.ends_with("/trade/cancel_all_orders"));
        e.handle(
            2.0,
            Event::HttpResponse {
                request: sweep.id,
                response: safe_cex_engine::Response {
                    status,
                    headers: "",
                    body,
                },
            },
        );
        let actions = after_failure_actions(&mut e);
        assert!(actions.iter().any(|action| matches!(action,
            Action::Notice(Notice::CommandFailed { command: 83, error }) if error.outcome == Some(outcome)
        )));
        assert!(after_failure_writes(&actions).is_empty());
    }
}

#[test]
fn unattributed_ordinary_cancel_echo_does_not_advance_symbol_sweep() {
    for symbol_sweep in [false, true] {
        for body in [
            r#"{"code":0,"data":{"successList":[{"orderId":"one"}],"failureList":[{"errorCode":20003}]}}"#,
            r#"{"code":0,"data":{"successList":[{"orderId":"one"}],"failureList":[{"orderId":"one","errorCode":20003}]}}"#,
            r#"{"code":0,"data":{"successList":[{"orderId":"one","errorCode":20003}],"failureList":[{"orderId":"unanswered","errorCode":20003}]}}"#,
        ] {
            let (mut e, socket) = startup();
            event(
                &mut e,
                socket,
                r#"{"ch":"order","data":{"event":"CREATE","symbol":"BTCUSDT","orderId":"unanswered","side":"Buy","orderType":"LIMIT","qty":"1","price":"100","status":"NEW"}}"#,
            );
            e.handle(
                1.0,
                Event::Command(if symbol_sweep {
                    Command::CancelSymbolOrders {
                        command: 82,
                        symbol: "BTCUSDT".into(),
                    }
                } else {
                    Command::CancelOrders {
                        command: 82,
                        ids: vec!["one".into(), "unanswered".into()],
                    }
                }),
            );
            let mut sent = requests(&mut e);
            while let Some(request) = sent.pop() {
                if request.url.ends_with("/tpsl/cancel_order") {
                    reply(
                        &mut e,
                        request.id,
                        r#"{"code":20007,"msg":"Order not found"}"#,
                    );
                    sent.extend(requests(&mut e));
                    continue;
                }
                assert!(request.url.ends_with("/trade/cancel_orders"));
                let payload = request.body.as_deref().unwrap();
                assert!(payload.contains(r#""orderId":"one""#), "{payload}");
                assert!(payload.contains(r#""orderId":"unanswered""#), "{payload}");
                reply(&mut e, request.id, body);
                let actions = safe_cex_engine::test_support::prepared_now(&mut e);
                assert!(actions.iter().any(|action| matches!(
                    action,
                    Action::Notice(Notice::CommandFailed { command: 82, error })
                        if error.outcome == Some(safe_cex_engine::Outcome::Unknown)
                            && error.partial.is_none()
                        && (symbol_sweep || error.elements.as_ref().is_some_and(|elements|
                            elements.iter().all(|row| matches!(row.result,
                                safe_cex_engine::write_plan::ElementResult::Unknown { .. }))))
                )));
                assert!(!actions.iter().any(|action| matches!(
                    action,
                    Action::Http(next) if next.method != safe_cex_engine::Method::Get
                )));
                assert_eq!(
                    e.store().order("one").unwrap().status,
                    OrderStatus::Canceled
                );
                break;
            }
            assert_eq!(
                e.store().order("one").unwrap().status,
                OrderStatus::Canceled
            );
            assert_eq!(
                e.store().order("unanswered").unwrap().status,
                OrderStatus::Open
            );
        }
    }
}

#[test]
fn symbol_cancel_hits_the_venue_with_no_order_in_the_store() {
    for answer in [r#"{"code":0}"#, r#"{"code":0,"data":{"successList":[]}}"#] {
        let (mut e, _) = startup();
        e.store_mut().set_orders(Vec::new());
        e.handle(
            1.0,
            Event::Command(Command::CancelSymbolOrders {
                command: 8,
                symbol: "BTCUSDT".into(),
            }),
        );
        let sent = requests(&mut e);
        let sweep = sent
            .iter()
            .find(|r| r.url.contains("cancel_all_orders"))
            .expect("swept");
        assert_eq!(sweep.body.as_deref(), Some(r#"{"symbol":"BTCUSDT"}"#));
        reply(&mut e, sweep.id, answer);
        assert!(
            safe_cex_engine::test_support::prepared_now(&mut e)
                .into_iter()
                .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 8, .. })))
        );
    }
}

// Live: this body came back while two of the batch's orders rested on the venue.
#[test]
fn a_refused_batch_stays_unknown_because_its_orders_may_rest() {
    let (mut e, _) = startup();
    let order = |client: &str| {
        let mut o: safe_cex_engine::model::PlaceOrderOpts =
            serde_json::from_value(serde_json::json!({
                "symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.001,"price":90000.0
            }))
            .unwrap();
        o.client_order_id = Some(client.into());
        o
    };
    e.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 77,
            orders: vec![order("a"), order("b")],
        }),
    );
    let r = requests(&mut e).remove(0);
    assert!(r.url.ends_with("batch_order"));
    e.handle(
        2.0,
        Event::HttpResponse {
            request: r.id,
            response: safe_cex_engine::Response {
                status: 200,
                headers: "",
                body: r#"{"code":20003,"data":null,"msg":"Insufficient balance"}"#,
            },
        },
    );
    let outcome = safe_cex_engine::test_support::prepared_now(&mut e)
        .into_iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { error, .. }) => Some(error.outcome),
            _ => None,
        });
    assert_eq!(outcome, Some(Some(safe_cex_engine::Outcome::Unknown)));
}

#[test]
fn a_duplicate_client_id_stays_unknown() {
    let (mut e, _) = startup();
    let mut order: safe_cex_engine::model::PlaceOrderOpts =
        serde_json::from_value(serde_json::json!({
            "symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.001,"price":9000
        }))
        .unwrap();
    order.client_order_id = Some("a".into());
    e.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 78,
            orders: vec![order],
        }),
    );
    let r = requests(&mut e).remove(0);
    e.handle(
        2.0,
        Event::HttpResponse {
            request: r.id,
            response: safe_cex_engine::Response {
                status: 200,
                headers: "",
                body: r#"{"code":30042,"data":null,"msg":"Client ID duplicate"}"#,
            },
        },
    );
    let outcome = safe_cex_engine::test_support::prepared_now(&mut e)
        .into_iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { error, .. }) => Some(error.outcome),
            _ => None,
        });
    assert_eq!(outcome, Some(Some(safe_cex_engine::Outcome::Unknown)));
}

/// The command's failure text, and whether any write went out, from one batch of actions.
fn failed_without_write(e: &mut TestEngine, command: u32) -> (String, bool) {
    let actions: Vec<_> = safe_cex_engine::test_support::prepared_now(e)
        .into_iter()
        .collect();
    let wrote = actions
        .iter()
        .any(|a| matches!(a, Action::Http(r) if r.method == safe_cex_engine::Method::Post));
    let error = actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: c, error }) if *c == command => {
                Some(error.legacy_text())
            }
            _ => None,
        })
        .expect("command failure");
    (error, wrote)
}
fn fallback_to_replacement(e: &mut TestEngine, command: u32) -> safe_cex_engine::HttpRequest {
    let actions = fallback_to_replacement_actions(e, command);
    after_failure_writes(&actions)[0].clone()
}

/// Drives an attached edit Bitunix refuses to the read of its cancelled order.
fn fallback_to_fill_read(e: &mut TestEngine, command: u32) -> safe_cex_engine::HttpRequest {
    e.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command,
            id: "one__tp".into(),
            price: Some(79.0),
            amount: None,
        }),
    );
    let r = requests(e).remove(0);
    reply(
        e,
        r.id,
        r#"{"code":20003,"msg":"The order does not support this operation"}"#,
    );
    let cancel = requests(e).remove(0);
    assert!(cancel.url.ends_with("/cancel_orders"));
    reply(
        e,
        cancel.id,
        r#"{"code":0,"data":{"successList":[{"orderId":"one"}],"failureList":[]}}"#,
    );
    let read = requests(e).remove(0);
    assert_eq!(read.method, safe_cex_engine::Method::Get, "{}", read.url);
    assert!(
        read.url.contains("get_order_detail?orderId=one"),
        "{}",
        read.url
    );
    read
}
fn final_detail(status: &str, filled: &str) -> String {
    format!(
        r#"{{"code":0,"data":{{"symbol":"BTCUSDT","orderId":"one","qty":"3","tradeQty":"{filled}","status":"{status}","orderType":"LIMIT","side":"SELL"}}}}"#
    )
}
fn fallback_to_replacement_actions(e: &mut TestEngine, command: u32) -> Vec<Action> {
    let read = fallback_to_fill_read(e, command);
    reply(e, read.id, &final_detail("CANCELED", "1"));
    safe_cex_engine::test_support::prepared_actions(e, 100.0)
}

#[test]
fn a_refused_attached_edit_places_only_what_had_not_filled() {
    // Live (2026-12-24), an entry cancelled after a partial fill reads PART_FILLED_CANCELED.
    // A rest off the size step goes down to it, never up.
    for (status, filled, rest) in [
        ("CANCELED", "1", "2"),
        ("PART_FILLED_CANCELED", "1", "2"),
        ("PART_FILLED_CANCELED", "1.0004", "1.999"),
        ("PART_FILLED_CANCELED", "2.9", "0.1"),
    ] {
        let (mut e, _) = startup();
        let read = fallback_to_fill_read(&mut e, 1110);
        let (body, warnings) = placed_rest(&mut e, 1110, read, &final_detail(status, filled));
        assert_eq!(body["qty"], rest, "{status} {filled}");
        assert_eq!(body["tpPrice"], "79");
        assert_eq!(body["side"], "SELL");
        assert_eq!(body["price"], "100");
        assert_eq!(
            warnings,
            [format!(
                "{filled} of 3 of your BTCUSDT order had filled before this edit. That part keeps its old stop loss at 110 and take profit at 80; the edit covers only the rest. Check your position."
            )]
        );
    }
}

/// The read's answer places the rest: its body, and what the trader is warned of on the way.
fn placed_rest(
    e: &mut TestEngine,
    command: u32,
    read: safe_cex_engine::HttpRequest,
    answer: &str,
) -> (serde_json::Value, Vec<String>) {
    reply(e, read.id, answer);
    let actions = safe_cex_engine::test_support::prepared_now(e);
    let writes = after_failure_writes(&actions);
    assert_eq!(writes.len(), 1, "{actions:?}");
    assert!(writes[0].url.ends_with("/place_order"));
    let body = serde_json::from_str(writes[0].body.as_deref().unwrap()).unwrap();
    let warnings = part_filled_warnings(&actions);
    reply(e, writes[0].id, r#"{"code":0,"data":{"orderId":"rest"}}"#);
    let ended = safe_cex_engine::test_support::prepared_now(e);
    assert!(after_failure_writes(&ended).is_empty());
    // An edit keeps Bitunix's first refusal and names the new order; a leg cancel succeeds.
    assert!(
        ended.iter().any(|a| match a {
            Action::Notice(Notice::CommandDone { command: c, .. }) => *c == command,
            Action::Notice(Notice::CommandFailed { command: c, error }) =>
                *c == command
                    && error.outcome.is_none()
                    && error
                        .partial
                        .as_ref()
                        .is_some_and(|p| p.order_ids == ["rest__tp"]),
            _ => false,
        }),
        "{ended:?}"
    );
    (body, warnings)
}
fn part_filled_warnings(actions: &[Action]) -> Vec<String> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::Event(event)) if event.code == "order.partially_filled" => {
                assert_eq!(event.level, safe_cex_engine::Level::Warn);
                Some(event.message.to_string())
            }
            _ => None,
        })
        .collect()
}
/// Cancels a leg of an entry the order list shows unfilled, up to the read of what filled.
fn leg_cancel_to_fill_read(
    e: &mut TestEngine,
    command: u32,
    leg: &str,
) -> safe_cex_engine::HttpRequest {
    list_entry_unfilled(e);
    e.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command,
            ids: vec![leg.into()],
        }),
    );
    let cancel = requests(e).remove(0);
    assert!(cancel.url.ends_with("/cancel_orders"));
    reply(
        e,
        cancel.id,
        r#"{"code":0,"data":{"successList":[{"orderId":"one"}],"failureList":[]}}"#,
    );
    let read = requests(e).remove(0);
    assert!(read.url.contains("get_order_detail?orderId=one"));
    read
}
/// `minTradeVolume` 0.5 over a 0.001 size step.
fn startup_with_minimum() -> TestEngine {
    let e = engine(Options {
        key: Some("replay-key".into()),
        secret: Some("replay-secret".into()),
        ..Options::default()
    });
    let pairs = PAIRS.replace(
        r#""basePrecision":3"#,
        r#""basePrecision":3,"minTradeVolume":"0.5""#,
    );
    assert_ne!(pairs, PAIRS);
    startup_serving(e, &pairs, TICKERS).0
}

#[test]
fn a_cancelled_leg_goes_from_the_rest_and_the_filled_part_is_named() {
    for (leg, name, kept, gone, price) in [
        ("one__tp", "take profit", "slPrice", "tpPrice", "110"),
        ("one__sl", "stop loss", "tpPrice", "slPrice", "80"),
    ] {
        let (mut e, _) = startup();
        let read = leg_cancel_to_fill_read(&mut e, 1120, leg);
        let (body, warnings) = placed_rest(
            &mut e,
            1120,
            read,
            &final_detail("PART_FILLED_CANCELED", "1"),
        );
        assert_eq!(body["qty"], "2");
        assert_eq!(body[kept], price);
        assert!(body.get(gone).is_none(), "{body}");
        assert_eq!(
            warnings,
            [format!(
                "1 of 3 of your BTCUSDT order had filled before its {name} was cancelled. That part still has its stop loss at 110 and take profit at 80; only the rest goes without the {name}. Check your position."
            )]
        );
    }
}

/// The filled part is on the position even if the rest is then refused.
#[test]
fn a_filled_part_is_named_even_when_the_rest_is_refused() {
    let (mut e, _) = startup();
    let read = leg_cancel_to_fill_read(&mut e, 1121, "one__tp");
    reply(&mut e, read.id, &final_detail("PART_FILLED_CANCELED", "1"));
    let actions = safe_cex_engine::test_support::prepared_now(&mut e);
    assert_eq!(part_filled_warnings(&actions).len(), 1);
    let write = after_failure_writes(&actions)[0].id;
    reply(
        &mut e,
        write,
        r#"{"code":20003,"msg":"Insufficient balance"}"#,
    );
    assert!(done(&mut e, 1121).is_err());
}

#[test]
fn a_leg_cancel_with_nothing_filled_warns_of_nothing() {
    let (mut e, socket) = startup();
    event(
        &mut e,
        socket,
        r#"{"ch":"order","data":{"event":"CREATE","symbol":"BTCUSDT","orderId":"two","side":"Buy","type":"LIMIT","qty":"3","price":"90","dealAmount":"0","tpPrice":"120","slPrice":"80"}}"#,
    );
    after_failure_actions(&mut e);
    e.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 1122,
            ids: vec!["two__tp".into()],
        }),
    );
    let cancel = parity_next_write(&mut e);
    reply(
        &mut e,
        cancel.id,
        r#"{"code":0,"data":{"successList":[{"orderId":"two"}],"failureList":[]}}"#,
    );
    let read = requests(&mut e).remove(0);
    let (body, warnings) = placed_rest(&mut e, 1122, read, &second_unfilled());
    assert_eq!(body["qty"], "3");
    assert!(warnings.is_empty(), "{warnings:?}");
}

/// Bitunix has no way to drop a leg from what already filled, so nothing is sent.
#[test]
fn a_leg_of_an_entry_listed_part_filled_is_not_cancelled() {
    for (ids, leg) in [
        (vec!["one__tp"], "take profit"),
        (vec!["one__sl"], "stop loss"),
        (vec!["one__tp", "one__sl"], "take profit"),
    ] {
        let (mut e, _) = startup();
        e.handle(
            1.0,
            Event::Command(Command::CancelOrders {
                command: 1123,
                ids: ids.iter().map(|id| (*id).into()).collect(),
            }),
        );
        let actions = safe_cex_engine::test_support::prepared_now(&mut e);
        assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
        let error = (actions.iter())
            .find_map(|a| match a {
                Action::Notice(Notice::CommandFailed { error, .. }) => Some(error),
                _ => None,
            })
            .expect("refused");
        assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
        assert_eq!(
            error.legacy_text(),
            format!(
                "1 of 3 of your BTCUSDT order has filled, so its {leg} was not cancelled. Bitunix puts it on the position once the order finishes or is cancelled. Cancel it on the position then."
            )
        );
        for id in ["one", "one__tp", "one__sl"] {
            assert_eq!(e.store().order(id).unwrap().status, OrderStatus::Open);
        }
    }
    // Cancelling the entry itself still takes its legs along.
    let (mut e, _) = startup();
    e.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 1124,
            ids: vec!["one".into(), "one__tp".into(), "one__sl".into()],
        }),
    );
    assert!(requests(&mut e)[0].url.ends_with("/cancel_orders"));
}

#[test]
fn a_rest_below_bitunixs_smallest_order_is_not_placed() {
    for (filled, left) in [("2.8", "0.2"), ("2.9999", "0.0001")] {
        let mut e = startup_with_minimum();
        let read = fallback_to_fill_read(&mut e, 1125);
        reply(
            &mut e,
            read.id,
            &final_detail("PART_FILLED_CANCELED", filled),
        );
        let (error, wrote) = failed_without_write(&mut e, 1125);
        assert!(!wrote);
        assert_eq!(
            error,
            format!(
                "{filled} of 3 of your BTCUSDT order had filled before this edit. The remaining {left} was not placed again because Bitunix’s smallest order is 0.5. The filled part keeps its old stop loss at 110 and take profit at 80. Check your position."
            )
        );
    }
    let mut e = startup_with_minimum();
    let read = leg_cancel_to_fill_read(&mut e, 1126, "one__sl");
    reply(
        &mut e,
        read.id,
        &final_detail("PART_FILLED_CANCELED", "2.8"),
    );
    let (error, wrote) = failed_without_write(&mut e, 1126);
    assert!(!wrote);
    assert_eq!(
        error,
        "2.8 of 3 of your BTCUSDT order had filled before its stop loss was cancelled. The remaining 0.2 was not placed again because Bitunix’s smallest order is 0.5. The filled part still has its stop loss at 110 and take profit at 80. Check your position."
    );
    // Without a published minimum, the size step is the smallest order.
    let (mut e, _) = startup();
    let read = fallback_to_fill_read(&mut e, 1127);
    reply(
        &mut e,
        read.id,
        &final_detail("PART_FILLED_CANCELED", "2.9999"),
    );
    let (error, wrote) = failed_without_write(&mut e, 1127);
    assert!(!wrote);
    assert!(
        error.contains(
            "The remaining 0.0001 was not placed again because Bitunix’s smallest order is 0.001."
        ),
        "{error}"
    );
    // Exactly the minimum is placed.
    let mut e = startup_with_minimum();
    let read = fallback_to_fill_read(&mut e, 1128);
    let (body, _) = placed_rest(
        &mut e,
        1128,
        read,
        &final_detail("PART_FILLED_CANCELED", "2.5"),
    );
    assert_eq!(body["qty"], "0.5");
}

#[test]
fn a_leg_cancel_that_places_nothing_says_cancel_not_edit() {
    for (status, filled, says) in [
        (
            "FILLED",
            "3",
            "Your BTCUSDT order filled before its take profit was cancelled, so the take profit is still active. Check your position.",
        ),
        (
            "PART_FILLED",
            "1",
            "Bitunix hasn’t finished cancelling your BTCUSDT order to remove its take profit, so nothing was placed. The order may still be open. Check your open orders and position before trying again.",
        ),
        (
            "EXPIRED",
            "1",
            "Bitunix ended your BTCUSDT order before its take profit was cancelled, so nothing was placed again. Check your position before trying again.",
        ),
        (
            "CANCELED",
            "4",
            "Bitunix didn’t confirm how much of your BTCUSDT order filled before it was cancelled to remove its take profit, so the rest was not placed again. Check your open orders and position before trying again.",
        ),
    ] {
        let (mut e, _) = startup();
        let read = leg_cancel_to_fill_read(&mut e, 1129, "one__tp");
        reply(&mut e, read.id, &final_detail(status, filled));
        let (error, wrote) = failed_without_write(&mut e, 1129);
        assert!(!wrote);
        assert_eq!(error, says);
    }
}

/// A read refused before it is sent leaves the entry cancelled and its fill unknown.
#[test]
fn a_fill_read_refused_before_sending_places_nothing() {
    let (mut e, _) = startup();
    e.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 1130,
            id: "one__tp".into(),
            price: Some(79.0),
            amount: None,
        }),
    );
    let edit = requests(&mut e).remove(0);
    reply(
        &mut e,
        edit.id,
        r#"{"code":20003,"msg":"The order does not support this operation"}"#,
    );
    let cancel = requests(&mut e).remove(0);
    reply(
        &mut e,
        cancel.id,
        r#"{"code":0,"data":{"successList":[{"orderId":"one"}],"failureList":[]}}"#,
    );
    let token = e
        .drain_actions()
        .find_map(|action| match action {
            Action::ManagedHttp(action) => match *action {
                safe_cex_engine::request_context::HttpAction::Prepare {
                    preparation,
                    request,
                    ..
                } if request.url.contains("get_order_detail") => Some(preparation),
                _ => None,
            },
            _ => None,
        })
        .expect("the read waits for its signature");
    e.http_preparation_failed(
        1.0,
        token,
        safe_cex_engine::request_context::Error::Invalid,
        safe_cex_engine::VenueError::new("signer refused")
            .outcome(safe_cex_engine::Outcome::NotSent),
    );
    let (error, wrote) = failed_without_write(&mut e, 1130);
    assert!(!wrote);
    assert_eq!(
        error,
        "Bitunix didn’t confirm how much of your BTCUSDT order filled before it was cancelled for this edit, so the rest was not placed again. Check your open orders and position before trying again."
    );
}

/// The size belongs to the entry: one sent with its stop is refused, not dropped.
#[test]
fn a_size_sent_with_an_attached_edit_is_refused_before_anything_is_sent() {
    let (mut e, _) = startup();
    e.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 1113,
            id: "one__tp".into(),
            price: Some(79.0),
            amount: Some(2.0),
        }),
    );
    let (error, wrote) = failed_without_write(&mut e, 1113);
    assert!(!wrote);
    assert!(
        error.contains("attached TP/SL quantity cannot be amended"),
        "{error}"
    );
}

#[test]
fn a_refused_attached_edit_places_nothing_once_its_order_has_filled() {
    for (status, filled) in [
        ("FILLED", "3"),
        ("CANCELED", "3"),
        ("PART_FILLED_CANCELED", "3"),
    ] {
        let (mut e, _) = startup();
        let read = fallback_to_fill_read(&mut e, 1111);
        reply(&mut e, read.id, &final_detail(status, filled));
        let (error, wrote) = failed_without_write(&mut e, 1111);
        assert!(!wrote, "{status}");
        assert!(
            error.contains("Your BTCUSDT order filled before its edit; the edit was not applied. Any stop loss or take profit it had stays at its old price. Check your position."),
            "{status}: {error}"
        );
    }
}

#[test]
fn a_refused_attached_edit_places_nothing_when_the_fill_is_not_known() {
    // Lost, still working, ended by Bitunix, unreadable, refused, another order or symbol,
    // an unknown status, more filled than ordered, and a total below a fill already seen.
    const UNREAD: &str = "Bitunix didn’t confirm how much of your BTCUSDT order filled before it was cancelled for this edit, so the rest was not placed again. Check your open orders and position before trying again.";
    const WORKING: &str = "Bitunix hasn’t finished cancelling your BTCUSDT order for this edit, so the edit was not applied and nothing was placed. The order may still be open. Check your open orders and position before trying again.";
    const ENDED: &str = "Bitunix ended your BTCUSDT order before its edit, so the edit was not applied and nothing was placed again. Check your position before trying again.";
    for (answer, says) in [
        (None, UNREAD),
        (Some(final_detail("PART_FILLED", "1")), WORKING),
        (Some(final_detail("NEW_", "1")), WORKING),
        (Some(final_detail("SYSTEM_CANCELED", "1")), ENDED),
        (Some(final_detail("EXPIRED", "1")), ENDED),
        (Some(final_detail("SOMETHING_NEW", "1")), UNREAD),
        (Some(r#"{"code":0,"data":null}"#.to_owned()), UNREAD),
        (
            Some(r#"{"code":10007,"msg":"sign error"}"#.to_owned()),
            UNREAD,
        ),
        (
            Some(final_detail("CANCELED", "1").replace("\"one\"", "\"two\"")),
            UNREAD,
        ),
        (
            Some(final_detail("CANCELED", "1").replace("BTCUSDT", "ETHUSDT")),
            UNREAD,
        ),
        (Some(final_detail("CANCELED", "4")), UNREAD),
        (Some(final_detail("CANCELED", "0")), UNREAD),
    ] {
        let (mut e, s) = startup();
        let read = fallback_to_fill_read(&mut e, 1112);
        event(
            &mut e,
            s,
            r#"{"ch":"order","data":{"event":"UPDATE","symbol":"BTCUSDT","orderId":"one","side":"Sell","qty":"3","dealAmount":"1","averagePrice":"100"}}"#,
        );
        match &answer {
            Some(body) => reply(&mut e, read.id, body),
            None => e.handle(
                0.0,
                Event::HttpFailed {
                    request: read.id,
                    error: "connection reset",
                },
            ),
        }
        let actions = after_failure_actions(&mut e);
        assert!(after_failure_writes(&actions).is_empty(), "{answer:?}");
        let errors: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                Action::Notice(Notice::CommandFailed {
                    command: 1112,
                    error,
                }) => Some(error),
                _ => None,
            })
            .collect();
        assert_eq!(errors.len(), 1, "{answer:?}: {actions:?}");
        // The edit was refused but its order is cancelled: never "not sent" or "refused".
        assert_eq!(errors[0].outcome, None, "{answer:?}");
        assert_eq!(
            errors[0].cause_code, None,
            "{answer:?}: a read wrote nothing"
        );
        assert_eq!(errors[0].legacy_text(), says, "{answer:?}");
    }
}

#[test]
// PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at packages/safe-cex/src/__tests__/reference/bitunix/bitunix.exchange.ts:1803-1815
fn unknown_fallback_cancel_without_proof_stops_before_replacement() {
    for cancel_body in [
        r#"{"code":0}"#,
        r#"{"code":0,"data":{"successList":[],"failureList":[]}}"#,
        r#"{"code":0,"data":{"successList":[],"failureList":[{"orderId":"one","errorCode":20003,"errorMsg":"row refused"}]}}"#,
        r#"{"code":0,"data":{"successList":[{"orderId":"one","errorCode":20003}]}}"#,
    ] {
        let (mut e, _) = startup();
        e.handle(
            1.0,
            Event::Command(Command::AmendOrder {
                command: 13,
                id: "one__tp".into(),
                price: Some(79.0),
                amount: None,
            }),
        );
        let amend = requests(&mut e).remove(0);
        reply(
            &mut e,
            amend.id,
            r#"{"code":20003,"msg":"The order does not support this operation"}"#,
        );
        let cancel = requests(&mut e).remove(0);
        reply(&mut e, cancel.id, cancel_body);
        let actions = after_failure_actions(&mut e);
        assert!(after_failure_writes(&actions).is_empty(), "{cancel_body}");
        assert_unknown_notice(&actions, 13, &[]);
    }
}

// Legacy TS uses the parent order's reduceOnly/default-false value when its
// attached edit falls back, including orders first observed on the private WS.
#[test]
fn after_failure_ws_only_attached_edit_uses_the_ts_fallback() {
    let (mut e, s) = startup();
    event(
        &mut e,
        s,
        r#"{"ch":"order","data":{"event":"CREATE","symbol":"BTCUSDT","orderId":"stray","side":"Buy","type":"LIMIT","qty":"1","price":"90","dealAmount":"0","tpPrice":"120"}}"#,
    );
    safe_cex_engine::test_support::prepared_now(&mut e)
        .into_iter()
        .for_each(drop);
    e.handle(
        2.0,
        Event::Command(Command::AmendOrder {
            command: 15,
            id: "stray".into(),
            price: Some(91.0),
            amount: None,
        }),
    );
    answer_legs_read(&mut e, "stray", "1", r#""tpPrice":"120""#);
    let modify = requests(&mut e).remove(0);
    assert!(
        modify.url.ends_with("/trade/modify_order"),
        "{}",
        modify.url
    );
    reply(
        &mut e,
        modify.id,
        r#"{"code":0,"data":{"orderId":"stray"}}"#,
    );
    safe_cex_engine::test_support::prepared_now(&mut e)
        .into_iter()
        .for_each(drop);
    assert!(
        e.store().order("stray__tp").is_some(),
        "the attached take profit"
    );

    e.handle(
        3.0,
        Event::Command(Command::AmendOrder {
            command: 16,
            id: "stray__tp".into(),
            price: Some(121.0),
            amount: None,
        }),
    );
    let drag = requests(&mut e).remove(0);
    assert!(drag.url.ends_with("/trade/modify_order"), "{}", drag.url);
    reply(
        &mut e,
        drag.id,
        r#"{"code":20003,"msg":"The order does not support this operation"}"#,
    );
    let cancel = requests(&mut e)
        .into_iter()
        .find(|request| request.url.ends_with("/cancel_orders"))
        .expect("TS fallback does not gate on reduce-only provenance");
    reply(
        &mut e,
        cancel.id,
        r#"{"code":10006,"msg":"cancel refused"}"#,
    );
    let (_, wrote) = failed_without_write(&mut e, 16);
    assert!(!wrote, "a failed fallback cancellation still stops");
}

fn parity_next_write(e: &mut TestEngine) -> safe_cex_engine::HttpRequest {
    for _ in 0..8 {
        let actions = after_failure_actions(e);
        if let Some(write) = after_failure_writes(&actions).first() {
            return (*write).clone();
        }
        let reads: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                Action::Http(r) => Some(r.clone()),
                _ => None,
            })
            .collect();
        assert!(!reads.is_empty(), "preparation has a pending read");
        for read in reads {
            let body = if read.url.contains("get_pending_positions") {
                POSITIONS
            } else if read.url.contains("get_pending_orders") {
                ORDERS
            } else {
                TPSL
            };
            reply(e, read.id, body);
        }
    }
    panic!("preparation did not release a write");
}

#[test]
// KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: bitunix | serial-batch-and-five-row-order-chunks
// TS packages/safe-cex/src/__tests__/reference/bitunix/bitunix.exchange.ts:2278-2288,2541-2574.
fn parity_sixth_off_tick_attached_trigger_is_sent_after_five_accepted_rows() {
    let (mut e, _) = startup();
    let rows = (0..6)
        .map(|i| {
            let mut row = order("");
            row.take_profit = Some(if i == 5 { 110000.04 } else { 110000.0 });
            row
        })
        .collect();
    e.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 1100,
            orders: rows,
        }),
    );
    let first = parity_next_write(&mut e);
    assert!(first.url.ends_with("/batch_order"));
    let body: serde_json::Value = serde_json::from_str(first.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["orderList"].as_array().unwrap().len(), 5);
    reply(
        &mut e,
        first.id,
        r#"{"code":0,"data":{"successList":[{"orderId":"1"},{"orderId":"2"},{"orderId":"3"},{"orderId":"4"},{"orderId":"5"}],"failureList":[]}}"#,
    );
    let actions = after_failure_actions(&mut e);
    assert!(after_failure_writes(&actions).is_empty());
    let timer = actions
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == 1000.0 => Some(*timer),
            _ => None,
        })
        .unwrap();
    e.handle(1000.0, Event::TimerFired { timer });
    let last = parity_next_write(&mut e);
    assert!(last.url.ends_with("/place_order"));
    let body: serde_json::Value = serde_json::from_str(last.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["tpPrice"], "110000.04");
    reply(&mut e, last.id, r#"{"code":0,"data":{"orderId":"6"}}"#);
    assert_eq!(done(&mut e, 1100).unwrap(), r#"["1","2","3","4","5","6"]"#);
}

#[test]
// KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: bitunix | standalone/full-position TP-SL
// TS packages/safe-cex/src/__tests__/reference/bitunix/bitunix.exchange.ts:2432-2456,2492-2515.
fn parity_standalone_tpsl_sends_below_minimum_second_row() {
    let (mut e, _) = startup();
    let mut markets = e.store().markets().to_vec();
    markets[0].limits.amount.min = 0.01;
    e.store_mut().set_markets(markets);
    let rows = [0.01, 0.001].map(|amount| {
        let mut row = order("");
        row.kind = safe_cex_engine::model::OrderType::StopLoss;
        row.price = Some(110000.04);
        row.amount = amount;
        row
    });
    e.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 1101,
            orders: rows.into(),
        }),
    );
    for (qty, id) in [("0.01", "first"), ("0.001", "tail")] {
        let write = parity_next_write(&mut e);
        assert!(write.url.ends_with("/tpsl/place_order"));
        let body: serde_json::Value = serde_json::from_str(write.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["slQty"], qty);
        assert_eq!(body["slPrice"], "110000");
        reply(
            &mut e,
            write.id,
            &format!(r#"{{"code":0,"data":{{"orderId":"{id}"}}}}"#),
        );
    }
    assert!(done(&mut e, 1101).is_ok());
}

#[test]
// KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: bitunix | cancel-kept-sibling-parent-rebuild
// TS packages/safe-cex/src/__tests__/reference/bitunix/bitunix.exchange.ts:1663-1729,2278-2288.
fn parity_parent_rebuild_sends_preserved_off_tick_sibling_after_cancel() {
    let (mut e, socket) = startup();
    event(
        &mut e,
        socket,
        // Both prices, as Bitunix never sends them, only set the state up: without one, the edit would read first.
        r#"{"ch":"order","data":{"event":"UPDATE","symbol":"BTCUSDT","orderId":"one","tpPrice":"80","slPrice":"110.04"}}"#,
    );
    after_failure_actions(&mut e);
    list_entry_unfilled(&mut e);
    e.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 1102,
            ids: vec!["one__tp".into()],
        }),
    );
    let cancel = parity_next_write(&mut e);
    assert!(cancel.url.ends_with("/cancel_orders"));
    reply(
        &mut e,
        cancel.id,
        r#"{"code":0,"data":{"successList":[{"orderId":"one"}],"failureList":[]}}"#,
    );
    let reads = requests(&mut e);
    assert_eq!(reads.len(), 1);
    assert!(reads[0].url.contains("get_order_detail"));
    reply(
        &mut e,
        reads[0].id,
        r#"{"code":0,"data":{"symbol":"BTCUSDT","orderId":"one","qty":"3","tradeQty":"1","status":"CANCELED","orderType":"LIMIT","side":"SELL"}}"#,
    );
    let replacement = parity_next_write(&mut e);
    assert!(replacement.url.ends_with("/place_order"));
    let body: serde_json::Value =
        serde_json::from_str(replacement.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["qty"], "2");
    assert_eq!(body["slPrice"], "110.04");
    assert!(body.get("tpPrice").is_none());
    reply(
        &mut e,
        replacement.id,
        r#"{"code":0,"data":{"orderId":"rebuilt"}}"#,
    );
    assert!(done(&mut e, 1102).is_ok());
}

#[test]
// KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: bitunix | cancel-recreate-edit-fallback
// TS packages/safe-cex/src/__tests__/reference/bitunix/bitunix.exchange.ts:1751-1815,2278-2288.
// This now deliberately differs from TS, which places the full size again (TEAL-1166).
fn parity_amend_fallback_sends_the_rounded_payload() {
    let (mut e, socket) = startup();
    event(
        &mut e,
        socket,
        // Both prices, as Bitunix never sends them, only set the state up: without one, the edit would read first.
        r#"{"ch":"order","data":{"event":"UPDATE","symbol":"BTCUSDT","orderId":"one","tpPrice":"80","slPrice":"110.04"}}"#,
    );
    after_failure_actions(&mut e);
    let replacement = fallback_to_replacement(&mut e, 1103);
    assert!(replacement.url.ends_with("/place_order"));
    let body: serde_json::Value =
        serde_json::from_str(replacement.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["qty"], "2");
    assert_eq!(body["slPrice"], "110");
    assert_eq!(body["tpPrice"], "79");
    reply(
        &mut e,
        replacement.id,
        r#"{"code":0,"data":{"orderId":"replaced"}}"#,
    );
    let actions = after_failure_actions(&mut e);
    assert!(after_failure_writes(&actions).is_empty());
    let error = actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed {
                command: 1103,
                error,
            }) => Some(error),
            _ => None,
        })
        .expect("journal retains the original amend refusal with successful replacement");
    assert_eq!(error.outcome, None);
    assert!(
        error
            .partial
            .as_ref()
            .unwrap()
            .order_ids
            .contains(&"replaced__tp".to_owned())
    );
}

#[test]
// The engine seals a replacement's 503 after the earlier definite amendment refusal.
fn unknown_fallback_replacement_http503_names_the_cancelled_entry() {
    let (mut e, _) = startup();
    let replacement = fallback_to_replacement(&mut e, 1107);
    e.handle(
        0.0,
        Event::HttpResponse {
            request: replacement.id,
            response: safe_cex_engine::Response {
                status: 503,
                headers: "",
                body: "{}",
            },
        },
    );
    let actions = after_failure_actions(&mut e);
    assert!(after_failure_writes(&actions).is_empty());
    let failures: Vec<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::CommandFailed {
                command: 1107,
                error,
            }) => Some(error),
            _ => None,
        })
        .collect();
    assert_eq!(failures.len(), 1, "one journal terminal");
    assert_eq!(failures[0].outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert_eq!(
        failures[0].message,
        "Bitunix couldn’t confirm this change.\nContext: Your BTCUSDT order was cancelled, but its replacement wasn’t confirmed. Check your open orders before trying again."
    );
}

#[test]
fn replacement_reply_retains_its_cause_after_earlier_amend_refusal() {
    use safe_cex_engine::{ErrorCause, ErrorKind, Outcome, Response};
    for (status, body, cause) in [
        (
            200,
            r#"{"code":0,"data":true}"#,
            ErrorCause::WriteDecodeUnproven,
        ),
        (404, "{}", ErrorCause::WriteHttp4xx),
    ] {
        let (mut e, _) = startup();
        let replacement = fallback_to_replacement(&mut e, 1109);
        e.handle(
            0.,
            Event::HttpResponse {
                request: replacement.id,
                response: Response {
                    status,
                    headers: "",
                    body,
                },
            },
        );
        let actions = after_failure_actions(&mut e);
        assert!(after_failure_writes(&actions).is_empty());
        assert!(
            actions.iter().any(|action| matches!(
                action,
                Action::Notice(Notice::CommandFailed { command: 1109, error })
                    if error.outcome == Some(Outcome::Unknown)
                        && error.kind == Some(ErrorKind::Rejected)
                        && error.cause_code == Some(cause)
            )),
            "{actions:?}"
        );
    }
}

#[test]
fn replacement_timeout_retains_original_refusal_kind_but_uses_attempt_cause() {
    let (mut e, _) = startup();
    let actions = fallback_to_replacement_actions(&mut e, 1108);
    assert_eq!(after_failure_writes(&actions).len(), 1);
    for action in actions {
        if let Action::SetTimer { timer, at_ms } = action
            && (20_000.0..=20_100.0).contains(&at_ms)
        {
            e.handle(at_ms, Event::TimerFired { timer });
        }
    }
    let actions = after_failure_actions(&mut e);
    let error = actions
        .iter()
        .find_map(|action| match action {
            Action::Notice(Notice::CommandFailed {
                command: 1108,
                error,
            }) => Some(error),
            _ => None,
        })
        .expect("released replacement timed out");
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::Rejected));
    assert_eq!(
        error.cause_code,
        Some(safe_cex_engine::ErrorCause::WriteTimeout)
    );
}

// Legacy allocation: packages/safe-cex/src/__tests__/reference/bitunix/bitunix.exchange.ts:2219,2292-2302.
fn assert_allocated_writes(amount: f64, maximum: f64, step: f64, expected: &[&str], sum: f64) {
    let (mut e, _) = startup();
    let mut markets = e.store().markets().to_vec();
    markets[0].precision.amount = step;
    markets[0].limits.amount.min = step;
    markets[0].limits.amount.max = maximum;
    e.store_mut().set_markets(markets);
    let mut opts = order("");
    opts.amount = amount;
    e.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 1200,
            orders: vec![opts],
        }),
    );
    let mut quantities = Vec::new();
    let mut actions = after_failure_actions(&mut e);
    for _ in 0..12 {
        if actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 1200, .. })))
        {
            assert_eq!(quantities, expected);
            let actual_sum: f64 = quantities
                .iter()
                .map(|q: &String| q.parse::<f64>().unwrap())
                .sum();
            assert!(
                (actual_sum - sum).abs() < 1e-12,
                "wire sum {actual_sum} differs from TS sum {sum}"
            );
            assert!(after_failure_writes(&actions).is_empty());
            return;
        }
        assert!(
            !actions.iter().any(|a| matches!(
                a,
                Action::Notice(Notice::CommandFailed { command: 1200, .. })
            )),
            "allocation failed before completion: {actions:?}"
        );
        let writes = after_failure_writes(&actions);
        if let Some(write) = writes.first() {
            assert_eq!(writes.len(), 1, "only one chunk is released at a time");
            let body: serde_json::Value =
                serde_json::from_str(write.body.as_deref().unwrap()).unwrap();
            let rows = body["orderList"]
                .as_array()
                .cloned()
                .unwrap_or_else(|| vec![body.clone()]);
            let first = quantities.len();
            quantities.extend(
                rows.iter()
                    .map(|row| row["qty"].as_str().unwrap().to_owned()),
            );
            let ids: Vec<_> = (first..quantities.len())
                .map(|i| serde_json::json!({"orderId":format!("alloc-{}",i+1)}))
                .collect();
            let data = if write.url.ends_with("/batch_order") {
                assert!(rows.len() <= 5);
                serde_json::json!({"successList":ids,"failureList":[]})
            } else {
                assert!(write.url.ends_with("/place_order"));
                assert_eq!(rows.len(), 1);
                ids[0].clone()
            };
            reply(
                &mut e,
                write.id,
                &serde_json::json!({"code":0,"data":data}).to_string(),
            );
        } else {
            let (timer, at) = actions
                .iter()
                .find_map(|a| match a {
                    Action::SetTimer { timer, at_ms } if *at_ms == 1000.0 => Some((*timer, *at_ms)),
                    _ => None,
                })
                .expect("next five-row chunk has the TS one-second cooldown");
            e.handle(at, Event::TimerFired { timer });
        }
        actions = after_failure_actions(&mut e);
    }
    panic!("allocation did not complete");
}

#[test]
fn alloc_26_5_1() {
    assert_allocated_writes(26.0, 5.0, 1.0, &["5", "4", "4", "4", "4", "4", "1"], 26.0);
}
#[test]
fn alloc_11_5_1() {
    assert_allocated_writes(11.0, 5.0, 1.0, &["4", "3", "3", "1"], 11.0);
}
#[test]
fn alloc_12_5_1() {
    assert_allocated_writes(12.0, 5.0, 1.0, &["4", "3", "3", "2"], 12.0);
}
#[test]
fn alloc_10_5_1() {
    assert_allocated_writes(10.0, 5.0, 1.0, &["5", "5"], 10.0);
}
#[test]
fn alloc_7_3_half_step() {
    assert_allocated_writes(7.0, 3.0, 0.5, &["2", "2", "2", "1"], 7.0);
}
#[test]
fn alloc_fractional_thousandth_step() {
    assert_allocated_writes(
        1.0005,
        0.3,
        0.001,
        &["0.225", "0.225", "0.225", "0.225", "0.1"],
        1.0,
    );
}
#[test]
fn alloc_at_maximum_control() {
    assert_allocated_writes(5.0, 5.0, 1.0, &["5"], 5.0);
}

#[test]
fn unknown_second_chunk_reports_accepted_ids_current_clients_and_withheld_tail() {
    let (mut e, _) = startup();
    e.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 1210,
            orders: (0..11)
                .map(|index| {
                    let mut row = order("");
                    row.client_order_id = Some(format!("inventory-{index}"));
                    row
                })
                .collect(),
        }),
    );
    let first = after_failure_actions(&mut e);
    let writes = after_failure_writes(&first);
    assert_eq!(writes.len(), 1);
    assert!(writes[0].url.ends_with("/batch_order"));
    reply(
        &mut e,
        writes[0].id,
        r#"{"code":0,"data":{"successList":[{"orderId":"1"},{"orderId":"2"},{"orderId":"3"},{"orderId":"4"},{"orderId":"5"}],"failureList":[]}}"#,
    );
    let paced = after_failure_actions(&mut e);
    assert!(after_failure_writes(&paced).is_empty());
    let timer = paced
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == 1000.0 => Some(*timer),
            _ => None,
        })
        .expect("TS chunk pacing");
    e.handle(1000.0, Event::TimerFired { timer });
    let second = after_failure_actions(&mut e);
    let writes = after_failure_writes(&second);
    assert_eq!(writes.len(), 1);
    let body: serde_json::Value = serde_json::from_str(writes[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(
        body["orderList"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["clientId"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "inventory-5",
            "inventory-6",
            "inventory-7",
            "inventory-8",
            "inventory-9"
        ]
    );
    reply(
        &mut e,
        writes[0].id,
        r#"{"code":20003,"msg":"Insufficient balance"}"#,
    );
    let actions = after_failure_actions(&mut e);
    assert!(after_failure_writes(&actions).is_empty());
    assert_unknown_notice(&actions, 1210, &["1", "2", "3", "4", "5"]);
    assert_unknown_inventory(
        &actions,
        1210,
        &[
            ("accepted", "orderId", "1"),
            ("accepted", "orderId", "2"),
            ("accepted", "orderId", "3"),
            ("accepted", "orderId", "4"),
            ("accepted", "orderId", "5"),
            ("currentRequest", "clientOrderId", "inventory-5"),
            ("currentRequest", "clientOrderId", "inventory-6"),
            ("currentRequest", "clientOrderId", "inventory-7"),
            ("currentRequest", "clientOrderId", "inventory-8"),
            ("currentRequest", "clientOrderId", "inventory-9"),
            ("withheld", "clientOrderId", "inventory-10"),
        ],
    );
}

#[test]
fn alloc_off_step_maximum_stays_within_it() {
    assert_allocated_writes(1.9, 0.95, 0.1, &["0.6", "0.6", "0.6", "0.1"], 1.9);
}

#[test]
fn alloc_whole_unit_off_step_maximum_stays_within_it() {
    assert_allocated_writes(5.0, 2.5, 1.0, &["2", "1", "1", "1"], 5.0);
}

#[test]
fn alloc_off_step_maximum_adds_up() {
    assert_allocated_writes(2.0, 0.95, 0.1, &["0.6", "0.6", "0.6", "0.2"], 2.0);
}

// AGT-115, live on Bitunix 2026-11-21: a stop_market with legs became a position TP/SL
// order without them, receipt `placed`. Every stop entry with a non-zero leg now refuses
// the whole command before any I/O, a plain limit beside it too.
#[test]
fn a_stop_entry_with_attached_legs_is_refused_before_any_io() {
    let stop_refusal = safe_cex_engine::model::stop_entry_legs_refusal("Bitunix");
    // AGT-120: a reduce-only one is refused by the engine first, with its own copy.
    for reduce in [false, true] {
        let refusal = if reduce {
            safe_cex_engine::model::REDUCE_ONLY_LEGS_REFUSAL.to_owned()
        } else {
            stop_refusal.clone()
        };
        for kind in [
            "stop_market",
            "take_profit_market",
            "conditional",
            "trailing_stop_market",
        ] {
            for legs in [
                r#","stopLoss":95000"#,
                r#","takeProfit":70000"#,
                r#","stopLoss":0,"takeProfit":70000"#,
            ] {
                let (mut e, _) = startup();
                let stop: PlaceOrderOpts = serde_json::from_str(&format!(
                r#"{{"symbol":"BTCUSDT","type":"{kind}","side":"sell","price":80000,"triggerPrice":80000,"amount":0.0021,"reduceOnly":{reduce}{legs}}}"#
            ))
            .unwrap();
                e.handle(
                    1.0,
                    Event::Command(Command::PlaceOrders {
                        command: 1,
                        orders: vec![order(""), stop],
                    }),
                );
                let actions = safe_cex_engine::test_support::prepared_now(&mut e);
                assert!(
                    !actions.iter().any(|a| matches!(a, Action::Http(_))),
                    "{kind}{legs}"
                );
                assert!(
                    actions.iter().any(|a| matches!(
                        a,
                        Action::Notice(Notice::CommandFailed { command: 1, error })
                            if error.legacy_text() == refusal
                                && error.outcome == Some(safe_cex_engine::Outcome::NotSent)
                    )),
                    "{kind}{legs}: {actions:?}"
                );
            }
        }
    }
}

/// The parent rebuild's follow-up read after an accepted cancel, lost or
/// inconclusive, ends known rather than Unknown, so it reports no outcome event.
#[test]
fn lost_or_inconclusive_rebuild_read_ends_known_without_an_unknown_event() {
    for lost in [true, false] {
        let (mut e, socket) = startup();
        event(
            &mut e,
            socket,
            r#"{"ch":"order","data":{"event":"UPDATE","symbol":"BTCUSDT","orderId":"one","slPrice":"110.04"}}"#,
        );
        after_failure_actions(&mut e);
        list_entry_unfilled(&mut e);
        e.handle(
            600.0, // once Bitunix's list has what the message told of
            Event::Command(Command::CancelOrders {
                command: 1104,
                ids: vec!["one__tp".into()],
            }),
        );
        let cancel = parity_next_write(&mut e);
        reply(
            &mut e,
            cancel.id,
            r#"{"code":0,"data":{"successList":[{"orderId":"one"}],"failureList":[]}}"#,
        );
        let reads = requests(&mut e);
        assert!(reads[0].url.contains("get_order_detail"));
        if lost {
            e.handle(
                0.0,
                Event::HttpFailed {
                    request: reads[0].id,
                    error: "connection reset",
                },
            );
        } else {
            reply(
                &mut e,
                reads[0].id,
                r#"{"code":0,"data":{"symbol":"BTCUSDT","orderId":"one","qty":"3","tradeQty":"1","status":"NEW","orderType":"LIMIT","side":"SELL"}}"#,
            );
        }
        let actions = safe_cex_engine::test_support::prepared_now(&mut e);
        let outcome = actions
            .iter()
            .find_map(|a| match a {
                Action::Notice(Notice::CommandFailed {
                    command: 1104,
                    error,
                }) => Some(error.outcome),
                _ => None,
            })
            .expect("the rebuild fails");
        let events = actions
            .iter()
            .filter(|a| matches!(a, Action::Notice(Notice::Event(event)) if event.code == "order.outcome_unknown"))
            .count();
        assert_eq!(outcome, None, "lost={lost}");
        assert_eq!(events, 0, "lost={lost}");
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.method != safe_cex_engine::Method::Get))
        );
    }
}

/// An entry Bitunix no longer has may have filled, which puts its take profit on the position:
/// removing that take profit is not done, and nothing is placed.
#[test]
fn a_leg_of_an_entry_already_gone_is_not_reported_removed() {
    for body in [
        r#"{"code":20007,"msg":"Order not found"}"#,
        r#"{"code":0,"data":{"successList":[],"failureList":[{"orderId":"one","errorCode":20007,"errorMsg":"Order not found"}]}}"#,
    ] {
        let (mut e, _) = startup();
        list_entry_unfilled(&mut e);
        e.handle(
            1.0,
            Event::Command(Command::CancelOrders {
                command: 1113,
                ids: vec!["one__tp".into()],
            }),
        );
        let cancel = requests(&mut e).remove(0);
        assert!(cancel.url.ends_with("/cancel_orders"));
        reply(&mut e, cancel.id, body);
        let actions = after_failure_actions(&mut e);
        assert!(after_failure_writes(&actions).is_empty(), "{body}");
        assert!(
            actions.iter().any(|a| matches!(
                a,
                Action::Notice(Notice::CommandFailed { command: 1113, error })
                    if error.outcome == Some(safe_cex_engine::Outcome::Rejected)
            )),
            "{body}: {actions:?}"
        );
    }
}

/// An order the exchange has and our list lacks (TEAL-1215).
#[test]
fn a_cancel_all_asks_the_exchange_what_is_open() {
    use safe_cex_engine::test_support::cancel_all_with_an_empty_list;
    let (mut e, _) = startup();
    cancel_all_with_an_empty_list(&mut e, 1., "BTCUSDT", |r| {
        let sweep = r.url.ends_with("/cancel_all_orders");
        sweep.then(|| r#"{"code":0,"data":{"successList":[],"failureList":[]}}"#.to_owned())
    })
    .asks_the_exchange("tpsl/get_pending_orders");
}

/// What the extra look costs when the exchange's list shows nothing either (TEAL-1215).
#[test]
fn a_cancel_all_is_done_once_the_exchange_lists_nothing() {
    use safe_cex_engine::test_support::cancel_all_with_an_empty_list;
    let (mut e, _) = startup();
    cancel_all_with_an_empty_list(&mut e, 1., "BTCUSDT", |r| {
        let body = if r.url.ends_with("/cancel_all_orders") {
            r#"{"code":0,"data":{"successList":[],"failureList":[]}}"#
        } else if r.url.contains("/tpsl/get_pending_orders") {
            r#"{"code":0,"data":[]}"#
        } else if r.url.contains("/get_pending_orders") {
            r#"{"code":0,"data":{"orderList":[],"total":"0"}}"#
        } else {
            return None;
        };
        Some(body.to_owned())
    })
    .is_done_within(20.);
}

/// Bitunix lists 10 orders unless asked for more: the eleventh is found and cancelled too (TEAL-1215).
#[test]
fn a_cancel_all_finds_more_than_ten_unknown_orders() {
    use safe_cex_engine::test_support::cancel_all_with_an_empty_list;
    let (mut e, _) = startup();
    let open = std::cell::Cell::new(true);
    let run = cancel_all_with_an_empty_list(&mut e, 1., "BTCUSDT", |r| {
        let rows = match (open.get(), r.url.contains("limit=100")) {
            (false, _) => 0,
            (true, true) => 11,
            (true, false) => 10,
        };
        let listed: Vec<_> = (1..=rows)
            .map(|n| {
                serde_json::json!({"orderId":format!("unknown-{n:02}"),"symbol":"BTCUSDT","side":"BUY",
                    "qty":"1","price":"90000","tradeQty":"0","orderType":"LIMIT","effect":"GTC",
                    "reduceOnly":false,"mtime":1})
            })
            .collect();
        let data = if r.url.ends_with("/cancel_all_orders") {
            serde_json::json!({"successList":[],"failureList":[]})
        } else if r.url.ends_with("/cancel_orders") {
            open.set(false);
            let body: serde_json::Value = serde_json::from_str(r.body.as_deref()?).ok()?;
            serde_json::json!({"successList":body["orderList"],"failureList":[]})
        } else if r.url.contains("/tpsl/get_pending_orders") {
            serde_json::json!([])
        } else if r.url.contains("/get_pending_orders") {
            serde_json::json!({"orderList":listed,"total":"11"})
        } else {
            return None;
        };
        Some(serde_json::json!({"code":0,"data":data}).to_string())
    });
    run.is_done_within(40.);
    let cancels = run
        .asked
        .iter()
        .filter(|r| r.url.ends_with("/cancel_orders"));
    let named: Vec<_> = cancels.filter_map(|r| r.body.as_deref()).collect();
    assert!(named.concat().contains("unknown-11"), "{named:?}");
}

/// An order the exchange accepted and no list shows yet: a list without it doesn't make it done (TEAL-1215).
#[test]
fn a_cancel_all_never_calls_an_unlisted_order_done() {
    use safe_cex_engine::test_support::cancel_all_beside_an_unlisted_order;
    let (mut e, _) = startup();
    cancel_all_beside_an_unlisted_order(&mut e, 1., Vec::new(), "BTCUSDT", "9001000001", |r| {
        let body = if r.url.ends_with("/cancel_all_orders") {
            r#"{"code":0,"data":{"successList":[],"failureList":[]}}"#
        } else if r.url.contains("/tpsl/get_pending_orders") {
            r#"{"code":0,"data":[]}"#
        } else if r.url.contains("/get_pending_orders") {
            r#"{"code":0,"data":{"orderList":[],"total":"0"}}"#
        } else {
            return None;
        };
        Some(body.to_owned())
    })
    .never_calls_done("9001000001");
}
