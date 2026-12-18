// Rule 5 (Sam, 2026-11-20): display pins move; outcome and no-resend assertions stay.
mod support;
mod trusted;
use safe_cex_engine::model::PlaceOrderOpts;
use safe_cex_engine::{Action, Command, Event, Method, Notice};
use support::*;
fn place(h: &mut Harness, raw: &str) {
    let orders: Vec<PlaceOrderOpts> = serde_json::from_str(raw).unwrap();
    h.handle(
        1.0,
        Event::Command(Command::PlaceOrders { command: 7, orders }),
    );
    h.collect();
}
fn done(h: &Harness) -> bool {
    h.actions
        .iter()
        .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 7, .. })))
}
/// No write follows; the only request is the uncertain write's reconcile snapshot.
fn only_reconcile_pending(h: &Harness) {
    let urls: Vec<_> = h.pending.iter().map(|r| r.url.as_str()).collect();
    assert_eq!(
        urls,
        ["https://openapi.blofin.com/api/v1/trade/orders-pending?limit=100"]
    );
}

fn seed_order(h: &mut Harness, id: &str, extra: &str) {
    h.ws(&format!(r#"{{"arg":{{"channel":"orders"}},"data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"{id}","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","price":"60000","state":"live"{extra}}}]}}"#));
}

fn seed_attached_entry(h: &mut Harness, filled: u32) {
    h.modes();
    h.reply("account/positions", r#"{"code":"0","data":[]}"#);
    h.reply(
        "balances",
        r#"{"code":"0","data":[{"balance":"1000","available":"1000","frozen":"0"}]}"#,
    );
    let state = if filled == 0 {
        "live"
    } else {
        "partially_filled"
    };
    h.reply("orders-pending", &format!(r#"{{"code":"0","data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"{filled}","price":"60000","state":"{state}","tpTriggerPrice":"65000","slTriggerPrice":"55000","slTriggerPriceType":"last"}}]}}"#));
    for path in [
        "orders-pending",
        "orders-tpsl-pending",
        "orders-algo-pending",
    ] {
        h.reply(path, r#"{"code":"0","data":[]}"#);
    }
}

#[test]
fn unknown_placement_rows_present_uncertainty_instead_of_rejection() {
    for (code, message) in [
        ("103013", "internal failure"),
        ("150003", "clientId already exist"),
        ("987654", "unlisted failure"),
    ] {
        let mut h = Harness::new();
        h.seed();
        place(
            &mut h,
            r#"[{"symbol":"BTCUSDT","type":"market","side":"buy","amount":1}]"#,
        );
        let request = h.take("batch-orders");
        let response = serde_json::json!({
            "code": "0", "data": [{"orderId": "0", "code": code, "msg": message}],
        });
        h.respond(request, &response.to_string());
        let [error] = h.failures.as_slice() else {
            panic!("{code}: expected one terminal failure");
        };
        assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
        let text = error.legacy_text();
        assert!(text.contains("confirm"), "{code}: {text}");
        assert!(
            text.replace("Check your open orders", "Check Open Orders")
                .contains("Check Open Orders"),
            "{code}: {text}"
        );
        assert!(!text.contains("rejected"), "{code}: {text}");
        assert_eq!(error.venue_code.as_deref(), Some(code));
        assert_eq!(error.venue_message.as_deref(), Some(message));
        assert!(
            h.pending
                .iter()
                .all(|r| r.method == safe_cex_engine::Method::Get)
        );
    }
}

#[test]
fn unknown_cancel_rows_present_uncertainty_instead_of_rejection() {
    for (code, top_level) in ["103013", "150003", "987654"]
        .into_iter()
        .flat_map(|code| [(code, false), (code, true)])
    {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        seed_order(&mut h, "12", "");
        h.handle(
            1.0,
            Event::Command(Command::CancelOrders {
                command: 7,
                ids: vec!["12".into()],
            }),
        );
        h.collect();
        let request = h.take("cancel-batch-orders");
        let response = if top_level {
            serde_json::json!({"code": code, "msg": "internal failure", "data": []})
        } else {
            serde_json::json!({
                "code": "0", "data": [{"orderId": "12", "code": code, "msg": "internal failure"}],
            })
        };
        h.respond(request, &response.to_string());
        let [error] = h.failures.as_slice() else {
            panic!("{code}: expected one terminal failure");
        };
        assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
        let text = error.legacy_text();
        assert!(text.contains("confirm"), "{code}: {text}");
        assert!(
            text.replace("Check your open orders", "Check Open Orders")
                .contains("Check Open Orders"),
            "{code}: {text}"
        );
        assert!(!text.contains("rejected"), "{code}: {text}");
        assert_eq!(error.venue_code.as_deref(), Some(code));
        assert_eq!(error.venue_message.as_deref(), Some("internal failure"));
        assert!(
            h.pending
                .iter()
                .all(|r| r.method == safe_cex_engine::Method::Get)
        );
    }
}

#[test]
fn unknown_top_level_placement_errors_present_uncertainty() {
    for code in ["103013", "150003", "987654"] {
        let mut h = Harness::new();
        h.seed();
        place(
            &mut h,
            r#"[{"symbol":"BTCUSDT","type":"market","side":"buy","amount":1}]"#,
        );
        let request = h.take("batch-orders");
        let response = serde_json::json!({"code": code, "msg": "internal failure", "data": []});
        h.respond(request, &response.to_string());
        let [error] = h.failures.as_slice() else {
            panic!("{code}: expected one terminal failure");
        };
        assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
        let text = error.legacy_text();
        assert!(text.contains("confirm"), "{code}: {text}");
        assert!(
            text.replace("Check your open orders", "Check Open Orders")
                .contains("Check Open Orders"),
            "{code}: {text}"
        );
        assert_eq!(error.venue_code.as_deref(), Some(code));
        assert_eq!(error.venue_message.as_deref(), Some("internal failure"));
        assert!(
            h.pending
                .iter()
                .all(|r| r.method == safe_cex_engine::Method::Get)
        );
    }
}

fn assert_codeless_write_requires_uncertainty(response: &str) {
    for cancel in [true, false] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        let path = if cancel {
            seed_order(&mut h, "12", "");
            h.handle(
                1.0,
                Event::Command(Command::CancelOrders {
                    command: 7,
                    ids: vec!["12".into()],
                }),
            );
            h.collect();
            "cancel-batch-orders"
        } else {
            place(
                &mut h,
                r#"[{"symbol":"BTCUSDT","type":"market","side":"buy","amount":1}]"#,
            );
            "batch-orders"
        };
        let request = h.take(path);
        h.respond(request, response);
        let [error] = h.failures.as_slice() else {
            panic!("{path}: expected one terminal failure");
        };
        assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
        let text = error.legacy_text();
        assert!(text.contains("confirm"), "{path}: {text}");
        assert!(
            text.replace("Check your open orders", "Check Open Orders")
                .contains("Check Open Orders"),
            "{path}: {text}"
        );
        assert!(!text.contains("rejected"), "{path}: {text}");
        assert!(
            h.pending
                .iter()
                .all(|r| r.method == safe_cex_engine::Method::Get)
        );
    }
}

#[test]
fn blank_write_error_code_requires_uncertainty_guidance() {
    assert_codeless_write_requires_uncertainty(r#"{"code":"","msg":"internal failure","data":[]}"#);
}

#[test]
fn missing_write_error_code_requires_uncertainty_guidance() {
    assert_codeless_write_requires_uncertainty(r#"{"msg":"internal failure","data":[]}"#);
}

fn assert_combined_leg_cancel_unknown(code: &str) {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1","state":"live"}]}"#);
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["91__take_profit".into()],
        }),
    );
    h.collect();
    let request = h.take("amend-tpsl");
    h.respond(
        request,
        &serde_json::json!({"code": code, "msg": "internal failure", "data": []}).to_string(),
    );
    let [error] = h.failures.as_slice() else {
        panic!("{:?}", h.failures)
    };
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    let text = error.legacy_text();
    assert!(
        text.contains("confirm")
            && text
                .replace("Check your open orders", "Check Open Orders")
                .contains("Check Open Orders"),
        "{text}"
    );
    assert!(
        !h.pending
            .iter()
            .any(|r| r.method == safe_cex_engine::Method::Post)
    );
}

#[test]
fn combined_leg_cancel_internal_code_retains_uncertainty_guidance() {
    assert_combined_leg_cancel_unknown("103013");
}

#[test]
fn combined_leg_cancel_blank_code_retains_uncertainty_guidance() {
    assert_combined_leg_cancel_unknown("");
}

#[test]
fn combined_leg_cancel_unlisted_code_retains_uncertainty_guidance() {
    assert_combined_leg_cancel_unknown("999999");
}

#[derive(Clone, Copy, Debug)]
enum WriteFailure<'a> {
    Response(u16, &'a str),
    HttpFailed,
    Timeout,
}

#[test]
fn dispatched_ambiguity_covers_every_write_path() {
    let responses = [
        (
            200,
            r#"{"code":"103013","msg":"internal failure","data":[]}"#,
        ),
        (200, r#"{"code":"","msg":"internal failure","data":[]}"#),
        (
            200,
            r#"{"code":"999999","msg":"internal failure","data":[]}"#,
        ),
        (
            400,
            r#"{"code":"103013","msg":"internal failure","data":[]}"#,
        ),
        (400, r#"{"code":"","msg":"internal failure","data":[]}"#),
        (
            400,
            r#"{"code":"999999","msg":"internal failure","data":[]}"#,
        ),
        (400, r#"{"msg":"internal failure","data":[]}"#),
        (400, "Bad Request"),
        (
            200,
            r#"{"code":"0","data":[{"orderId":"12","tpslId":"91","algoId":"78","code":"103013","msg":"internal failure"}]}"#,
        ),
        (
            200,
            r#"{"code":"0","data":[{"orderId":"12","tpslId":"91","algoId":"78","code":"999999","msg":"internal failure"}]}"#,
        ),
        (
            200,
            r#"{"code":"0","data":[{"orderId":"12","tpslId":"91","algoId":"78","code":"","msg":"internal failure"}]}"#,
        ),
        (
            400,
            r#"{"code":"0","data":[{"orderId":"12","tpslId":"91","algoId":"78","code":"103013","msg":"internal failure"}]}"#,
        ),
        (
            400,
            r#"{"code":"0","data":[{"orderId":"12","tpslId":"91","algoId":"78","code":"999999","msg":"internal failure"}]}"#,
        ),
        (
            400,
            r#"{"code":"0","data":[{"orderId":"12","tpslId":"91","algoId":"78","code":"","msg":"internal failure"}]}"#,
        ),
        (
            200,
            r#"{"code":"0","data":[{"orderId":"12","tpslId":"91","algoId":"78","code":"102014","msg":"refused"},{"orderId":"12","tpslId":"91","algoId":"78","code":"103013","msg":"internal failure"}]}"#,
        ),
        (
            200,
            r#"{"code":"0","data":[{"orderId":"12","tpslId":"91","algoId":"78","code":"102014","msg":"refused"},{"orderId":"12","tpslId":"91","algoId":"78","code":"999999","msg":"internal failure"}]}"#,
        ),
        (
            200,
            r#"{"code":"0","data":[{"orderId":"12","tpslId":"91","algoId":"78","code":"102014","msg":"refused"},{"orderId":"12","tpslId":"91","algoId":"78","code":"","msg":"internal failure"}]}"#,
        ),
        (
            200,
            r#"{"code":"102014","msg":"envelope refusal","data":[{"orderId":"12","tpslId":"91","algoId":"78","code":"103013","msg":"internal failure"}]}"#,
        ),
        (
            200,
            r#"{"code":"102014","msg":"envelope refusal","data":[{"orderId":"12","tpslId":"91","algoId":"78","code":"999999","msg":"internal failure"}]}"#,
        ),
        (
            200,
            r#"{"code":"102014","msg":"envelope refusal","data":[{"orderId":"12","tpslId":"91","algoId":"78","code":"","msg":"internal failure"}]}"#,
        ),
        (
            400,
            r#"{"code":"102014","msg":"envelope refusal","data":[{"orderId":"12","tpslId":"91","algoId":"78","code":"103013","msg":"internal failure"}]}"#,
        ),
        (
            400,
            r#"{"code":"102014","msg":"envelope refusal","data":[{"orderId":"12","tpslId":"91","algoId":"78","code":"999999","msg":"internal failure"}]}"#,
        ),
        (
            400,
            r#"{"code":"102014","msg":"envelope refusal","data":[{"orderId":"12","tpslId":"91","algoId":"78","code":"","msg":"internal failure"}]}"#,
        ),
        (429, "{}"),
        (429, r#"{"code":"152401","msg":"Invalid signature"}"#),
        (200, r#"{"code":"429","msg":"Too Many Requests"}"#),
        (
            200,
            r#"{"code":"0","data":[{"orderId":"12","tpslId":"91","code":"429","msg":"Too Many Requests"}]}"#,
        ),
        (408, r#"{"code":"152401","msg":"Invalid signature"}"#),
        (500, r#"{"code":"152401","msg":"Invalid signature"}"#),
        (503, r#"{"code":"152401","msg":"Invalid signature"}"#),
    ];
    assert_dispatched_ambiguity(
        responses
            .into_iter()
            .map(|(status, body)| WriteFailure::Response(status, body)),
    );
}

#[test]
fn dispatched_http_failed_covers_every_write_path() {
    assert_dispatched_ambiguity([WriteFailure::HttpFailed]);
}

#[test]
fn dispatched_timeout_covers_every_write_path() {
    assert_dispatched_ambiguity([WriteFailure::Timeout]);
}

#[test]
fn uncertain_batch_envelopes_override_placement_rows_before_put_back() {
    assert_uncertain_batch_envelopes(&[
        "create",
        "protective-create",
        "algo-create",
        "amend-replacement",
        "protective-replacement",
        "protective-put-back",
    ]);
}

#[test]
fn uncertain_batch_envelopes_override_cancellation_rows_before_replacement() {
    assert_uncertain_batch_envelopes(&[
        "cancel",
        "protective-cancel",
        "algo-cancel",
        "combined-cancel",
        "amend",
    ]);
}

fn assert_uncertain_batch_envelopes(operations: &[&str]) {
    for envelope in ["103013", "999999", "", "429"] {
        for row_code in ["102014", "0", "1000", "102068", "103013", "999999", ""] {
            for status in [200, 400] {
                for single in [false, true] {
                    let row = serde_json::json!({
                        "orderId": "12", "tpslId": "91", "algoId": "78", "code": row_code,
                        "msg": if row_code == "0" { "success" } else { "row reply" },
                    });
                    let data = if single {
                        row
                    } else {
                        serde_json::json!([row])
                    };
                    let response = serde_json::json!({
                        "code": envelope, "msg": "uncertain envelope", "data": data,
                    })
                    .to_string();
                    assert_dispatched_ambiguity_for(
                        [WriteFailure::Response(status, &response)],
                        operations,
                    );
                }
            }
        }
    }
}

fn assert_dispatched_ambiguity<'a>(failures: impl IntoIterator<Item = WriteFailure<'a>>) {
    assert_dispatched_ambiguity_for(
        failures,
        &[
            "create",
            "protective-create",
            "algo-create",
            "amend",
            "amend-replacement",
            "protective-replacement",
            "protective-put-back",
            "cancel",
            "protective-amend",
            "protective-cancel",
            "algo-amend",
            "algo-cancel",
            "attached-amend",
            "combined-tp-cancel",
            "combined-sl-cancel",
            "leverage",
            "margin-mode",
            "position-mode",
            "combined-cancel",
        ],
    );
}

fn assert_dispatched_ambiguity_for<'a>(
    failures: impl IntoIterator<Item = WriteFailure<'a>>,
    operations: &[&str],
) {
    for failure in failures {
        for &operation in operations {
            let mut h = Harness::new();
            h.open_private();
            // A plain limit's edits are native, so "amend" and "amend-replacement" cancel
            // and re-place a partly filled entry for its take-profit edit.
            if matches!(
                operation,
                "amend"
                    | "amend-replacement"
                    | "protective-replacement"
                    | "protective-put-back"
                    | "attached-amend"
            ) {
                seed_attached_entry(&mut h, if operation != "attached-amend" { 4 } else { 0 });
            } else {
                h.seed();
                seed_order(&mut h, "12", "");
            }
            let sibling = if operation.starts_with("combined-") {
                r#","slTriggerPrice":"55000","slOrderPrice":"-1""#
            } else {
                ""
            };
            h.ws(&format!(r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"index","state":"live"{sibling}}}]}}"#));
            h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","algoId":"78","orderType":"trigger","side":"buy","size":"3","triggerPrice":"61000","orderPrice":"60900","triggerPriceType":"mark","marginMode":"isolated","positionSide":"long","state":"live"}]}"#);
            fresh_prices(&mut h);
            let protective =
                h.e.store()
                    .orders()
                    .iter()
                    .find(|o| o.kind == safe_cex_engine::model::OrderType::TakeProfit)
                    .unwrap()
                    .id
                    .clone();
            let (command, path) = match operation {
                "create" | "protective-create" | "algo-create" => {
                    let kind = match operation {
                        "create" => "market",
                        "protective-create" => "stop_market",
                        _ => "conditional",
                    };
                    let orders = serde_json::from_value(serde_json::json!([{"symbol":"BTCUSDT","type":kind,"side":"sell","amount":1,"price":55000,"triggerPrice":61000,"reduceOnly":operation != "algo-create"}])).unwrap();
                    (
                        Command::PlaceOrders { command: 7, orders },
                        match operation {
                            "create" => "batch-orders",
                            "protective-create" => "order-tpsl",
                            _ => "order-algo",
                        },
                    )
                }
                "amend"
                | "amend-replacement"
                | "protective-replacement"
                | "protective-put-back"
                | "protective-amend"
                | "attached-amend"
                | "algo-amend" => (
                    Command::AmendOrder {
                        command: 7,
                        id: match operation {
                            "amend" | "amend-replacement" => "12__take_profit".into(),
                            "protective-replacement" | "protective-put-back" | "attached-amend" => {
                                "12__stop_loss".into()
                            }
                            "algo-amend" => "78".into(),
                            _ => protective.clone(),
                        },
                        price: Some(
                            if operation == "protective-replacement"
                                || operation == "protective-put-back"
                                || operation == "attached-amend"
                            {
                                56000.0
                            } else {
                                66000.0
                            },
                        ),
                        amount: None,
                    },
                    match operation {
                        "amend"
                        | "amend-replacement"
                        | "protective-replacement"
                        | "protective-put-back" => "cancel-batch-orders",
                        "attached-amend" => "amend-order",
                        "algo-amend" => "amend-algo",
                        _ => "amend-tpsl",
                    },
                ),
                "cancel" | "protective-cancel" | "algo-cancel" | "combined-tp-cancel"
                | "combined-sl-cancel" | "combined-cancel" => (
                    Command::CancelOrders {
                        command: 7,
                        ids: if operation == "combined-cancel" {
                            vec!["91__take_profit".into(), "91__stop_loss".into()]
                        } else {
                            vec![match operation {
                                "cancel" => "12".into(),
                                "algo-cancel" => "78".into(),
                                "combined-tp-cancel" => "91__take_profit".into(),
                                "combined-sl-cancel" => "91__stop_loss".into(),
                                _ => protective.clone(),
                            }]
                        },
                    },
                    match operation {
                        "cancel" => "cancel-batch-orders",
                        "algo-cancel" => "cancel-algo",
                        "combined-tp-cancel" | "combined-sl-cancel" => "amend-tpsl",
                        _ => "cancel-tpsl",
                    },
                ),
                "margin-mode" => (
                    Command::SetMarginType {
                        command: 7,
                        symbol: "BTCUSDT".into(),
                        isolated: true,
                    },
                    "set-margin-mode",
                ),
                "position-mode" => (
                    Command::SetPositionMode {
                        command: 7,
                        symbol: None,
                        hedged: true,
                    },
                    "set-position-mode",
                ),
                _ => (
                    Command::SetLeverage {
                        command: 7,
                        symbol: "BTCUSDT".into(),
                        leverage: 30.0,
                        side: None,
                    },
                    "set-leverage",
                ),
            };
            h.handle(1.0, Event::Command(command));
            h.collect();
            assert!(
                h.pending.iter().any(|r| r.url.contains(path)),
                "{operation}: {:?}",
                h.failures
            );
            let mut request = h.take(path);
            if matches!(
                operation,
                "amend-replacement" | "protective-replacement" | "protective-put-back"
            ) {
                h.respond(
                    request,
                    r#"{"code":"0","data":[{"orderId":"12","code":"0"}]}"#,
                );
                let (timer, at) = h
                    .actions
                    .iter()
                    .rev()
                    .find_map(|a| match a {
                        Action::SetTimer { timer, at_ms } if *at_ms == h.now + 350.0 => {
                            Some((*timer, *at_ms))
                        }
                        _ => None,
                    })
                    .unwrap();
                h.handle(at, Event::TimerFired { timer });
                h.collect();
                h.reply("order-detail", r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","state":"canceled","filledSize":"4"}}"#);
                request = h.take("batch-orders");
                if operation == "protective-put-back" {
                    h.respond(
                        request,
                        r#"{"code":"102014","msg":"trigger refused","data":[]}"#,
                    );
                    request = h.take("batch-orders");
                }
            }
            assert_eq!(request.method, safe_cex_engine::Method::Post, "{operation}");
            let settings = h.e.store().setting("BTCUSDT").unwrap();
            let live_orders = |h: &Harness| {
                serde_json::to_value(
                    h.e.store()
                        .orders()
                        .iter()
                        .filter(|o| o.status != safe_cex_engine::model::OrderStatus::Creating)
                        .cloned()
                        .map(|mut order| {
                            // Pending UI statuses clear when the command ends.
                            if matches!(
                                order.status,
                                safe_cex_engine::model::OrderStatus::Updating
                                    | safe_cex_engine::model::OrderStatus::Canceling
                            ) {
                                order.status = safe_cex_engine::model::OrderStatus::Open;
                            }
                            order
                        })
                        .collect::<Vec<_>>(),
                )
                .unwrap()
            };
            let orders = live_orders(&h);
            match failure {
                WriteFailure::Response(status, response) => {
                    h.respond_status(request, status, response)
                }
                WriteFailure::HttpFailed => {
                    h.handle(
                        h.now + 1.,
                        Event::HttpFailed {
                            request: request.id,
                            error: "fixture connection reset",
                        },
                    );
                    h.collect();
                }
                WriteFailure::Timeout => {
                    let deadline = h.now + f64::from(request.timeout_ms.unwrap());
                    let timer = h
                        .actions
                        .iter()
                        .rev()
                        .find_map(|action| match action {
                            Action::SetTimer { timer, at_ms } if *at_ms == deadline => Some(*timer),
                            _ => None,
                        })
                        .expect("released write has a deadline timer");
                    h.handle(deadline, Event::TimerFired { timer });
                    h.collect();
                }
            }
            assert_eq!(h.failures.len(), 1, "{operation} {failure:?}");
            let error = &h.failures[0];
            assert_eq!(
                error.outcome,
                Some(safe_cex_engine::Outcome::Unknown),
                "{operation} {failure:?}: {error:?}"
            );
            if matches!(failure, WriteFailure::HttpFailed) {
                assert!(
                    error.legacy_text().contains("fixture connection reset")
                        || error
                            .venue_message
                            .as_deref()
                            .is_some_and(|message| message.contains("fixture connection reset")),
                    "transport diagnostic retained: {operation}: {error:?}"
                );
                if operation != "protective-put-back" {
                    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::Network));
                }
            }
            if matches!(failure, WriteFailure::Timeout) && operation != "protective-put-back" {
                assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::Timeout));
            }
            assert_eq!(error.protection, None, "{operation} {failure:?}: {error:?}");
            assert!(
                error.message.to_lowercase().contains("confirm"),
                "{operation} {failure:?}: {error:?}"
            );
            // A setting is no order, so its guidance names the setting (TEALSTREET-NEXT-ESS).
            let guidance = if matches!(operation, "leverage" | "margin-mode" | "position-mode") {
                error
                    .message
                    .contains("Check the setting before trying again.")
            } else {
                error
                    .message
                    .replace("Check your open orders", "Check Open Orders")
                    .contains("Check Open Orders")
            };
            assert!(guidance, "{operation} {failure:?}: {error:?}");
            assert!(
                !error.message.contains("refused")
                    || (operation == "protective-put-back" && error.message.contains("confirm")),
                "{operation} {failure:?}: {error:?}"
            );
            assert!(!error.message.contains("has no stop"), "{error:?}");
            let unknown_events = h
                .actions
                .iter()
                .filter(|action| {
                    matches!(action, Action::Notice(Notice::Event(event))
                        if event.code == "order.outcome_unknown")
                })
                .count();
            assert_eq!(unknown_events, 1, "exactly once: {operation} {failure:?}");
            for action in &h.actions {
                if let Action::Notice(Notice::CommandError {
                    command: 7,
                    message,
                }) = action
                {
                    assert!(
                        message.contains("confirm")
                            && message
                                .replace("Check your open orders", "Check Open Orders")
                                .contains("Check Open Orders"),
                        "warning uses final outcome: {operation} {failure:?}: {message}"
                    );
                }
            }
            let after = h.e.store().setting("BTCUSDT").unwrap();
            assert_eq!(after.leverage.to_bits(), settings.leverage.to_bits());
            assert_eq!(
                after.buy_leverage.map(f64::to_bits),
                settings.buy_leverage.map(f64::to_bits)
            );
            assert_eq!(
                after.sell_leverage.map(f64::to_bits),
                settings.sell_leverage.map(f64::to_bits)
            );
            assert_eq!(after.margin_type, settings.margin_type);
            assert!(!h.e.store().hedged());
            assert_eq!(live_orders(&h), orders, "{operation} {failure:?}");
            assert!(
                h.pending
                    .iter()
                    .all(|r| r.method == safe_cex_engine::Method::Get),
                "no resend or put-back: {operation}"
            );
        }
    }
}
#[test]
fn bybit_execution_controls_reject_entire_batch_before_writes() {
    for (field, value) in [
        (
            "bybitBbo",
            serde_json::json!({"sideType":"Queue","level":1}),
        ),
        ("bybitSlippageToleranceTicks", serde_json::json!(2)),
    ] {
        let mut h = Harness::new();
        h.seed();
        let mut orders = serde_json::json!([
            {"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":60000,"clientOrderId":"first"},
            {"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":60000,"clientOrderId":"second"}
        ]);
        orders[1][field] = value;
        place(&mut h, &orders.to_string());
        assert!(h.pending.is_empty());
        assert!(h.e.store().orders().is_empty());
        assert!(h.actions.iter().any(|a| matches!(
            a,
            Action::Notice(Notice::CommandFailed { command: 7, error }) if error.legacy_text().contains("Bybit")
        )));
    }
}

#[test]
fn invalid_final_caller_id_rejects_whole_batch_before_any_write() {
    let mut h = Harness::new();
    h.seed();
    place(
        &mut h,
        r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":60000,"clientOrderId":"valid"},{"symbol":"BTCUSDT","type":"market","side":"buy","amount":1,"clientOrderId":"bad-id"}]"#,
    );
    assert!(h.pending.is_empty());
    assert!(done(&h));
    assert!(h.e.store().orders().is_empty());
}
#[test]
fn caller_id_is_verbatim_and_brackets_stay_on_normal_batch() {
    let mut h = Harness::new();
    h.seed();
    place(
        &mut h,
        r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1.23,"price":60000.04,"clientOrderId":"Bare123"},{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":2,"price":60000,"takeProfit":65000,"stopLoss":55000}]"#,
    );
    let r = h.take("batch-orders");
    let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    assert_eq!(p[0]["clientOrderId"], "Bare123");
    assert_eq!(p[0]["size"], "1.2");
    assert_eq!(p[0]["price"], "60000");
    assert_eq!(p[1]["attachAlgoOrders"][0]["slTriggerPrice"], "55000");
    h.respond(r,r#"{"code":"0","data":[{"orderId":"1","code":"0","msg":"Order placed"},{"orderId":"2","code":"0","msg":"success"}]}"#);
    assert!(!done(&h));
    assert!(h.e.store().orders().is_empty());
}
#[test]
fn lost_placement_response_is_never_retried() {
    let mut h = Harness::new();
    h.seed();
    place(
        &mut h,
        r#"[{"symbol":"BTCUSDT","type":"market","side":"buy","amount":1}]"#,
    );
    let r = h.take("batch-orders");
    h.handle(
        2.0,
        Event::HttpFailed {
            request: r.id,
            error: "response lost after acceptance",
        },
    );
    h.collect();
    assert!(done(&h));
    only_reconcile_pending(&h);
    assert!(h.e.store().orders().is_empty());
}
#[test]
fn successful_envelope_does_not_hide_mismatched_or_failed_cancel_rows() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    seed_order(&mut h, "12", "");
    seed_order(&mut h, "123", "");
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["12".into()],
        }),
    );
    h.collect();
    h.reply(
        "cancel-batch-orders",
        r#"{"code":"0","data":[{"orderId":"123","code":"1000"}]}"#,
    );
    assert!(done(&h));
    assert!(h.e.store().order("12").is_some());
    assert!(h.e.store().order("123").is_some());
    h.actions.clear();
    h.handle(
        2.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["12".into()],
        }),
    );
    h.collect();
    h.reply(
        "cancel-batch-orders",
        r#"{"code":"0","data":[{"orderId":"12","code":"500","msg":"permission denied"}]}"#,
    );
    assert!(done(&h));
    assert!(h.e.store().order("12").is_some());
}
#[test]
fn already_gone_cancel_only_removes_correlated_identity() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    seed_order(&mut h, "12", "");
    seed_order(&mut h, "123", "");
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["12".into()],
        }),
    );
    h.collect();
    h.reply("cancel-batch-orders",r#"{"code":"1","data":[{"orderId":"12","code":"1000","msg":"Cancel failed as the order has been filled, triggered, canceled or does not exist"}]}"#);
    assert!(!done(&h));
    assert!(h.e.store().order("12").is_none());
    assert!(h.e.store().order("123").is_some());
}
#[test]
fn rejected_cancel_prevents_amend_replacement() {
    let mut h = Harness::new();
    h.open_private();
    seed_replaceable(&mut h);
    amend_normal(&mut h);
    h.reply(
        "cancel-batch-orders",
        r#"{"code":"0","data":[{"orderId":"12","code":"500","msg":"denied"}]}"#,
    );
    assert!(done(&h));
    only_reconcile_pending(&h);
}
#[test]
fn a_refused_take_profit_edit_leaves_it_in_place() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"index","state":"live"}]}"#);
    let id =
        h.e.store()
            .orders()
            .iter()
            .find(|o| o.kind == safe_cex_engine::model::OrderType::TakeProfit)
            .expect("the resting take profit")
            .id
            .clone();
    h.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 7,
            id,
            price: Some(66000.0),
            amount: None,
        }),
    );
    h.collect();
    let r = h.take("amend-tpsl");
    let body: serde_json::Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
    assert_eq!(
        body,
        serde_json::json!({"instId":"BTC-USDT","tpslId":"91","newTpTriggerPrice":"66000"})
    );
    h.respond(
        r,
        r#"{"code":"102014","msg":"trigger refused","data":null}"#,
    );
    let error = h
        .actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(safe_cex_engine::Notice::CommandFailed { error, .. }) => Some(error),
            _ => None,
        })
        .expect("a failure");
    assert!(
        error.message.contains("BTCUSDT take profit is unchanged"),
        "{}",
        error.message
    );
    assert!(!h.pending.iter().any(|r| r.url.contains("cancel")));
}

/// Fresh mark, last and index prices: a replaced stop's cancel needs them.
fn fresh_prices(h: &mut Harness) {
    h.e.store_mut().update_ticker("BTCUSDT", |t| {
        t.mark = 60010.0;
        t.last = 60005.0;
        t.index = 60000.0;
    });
}

#[test]
fn conditional_amend_preserves_nested_protection_and_native_execution_provenance() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","algoId":"77","orderType":"trigger","side":"buy","size":"3","triggerPrice":"61000","orderPrice":"60900","triggerPriceType":"mark","marginMode":"isolated","positionSide":"long","state":"live","attachAlgoOrders":[{"tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"index","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"mark"}]}]}"#);
    fresh_prices(&mut h);
    h.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: "77".into(),
            price: Some(62000.0),
            amount: None,
        }),
    );
    h.collect();
    h.reply(
        "cancel-algo",
        r#"{"code":"0","data":{"algoId":"77","code":"0"}}"#,
    );
    let timer = h
        .actions
        .iter()
        .rev()
        .find_map(|a| {
            if let Action::SetTimer { timer, at_ms } = a
                && *at_ms == h.now + 350.0
            {
                Some(*timer)
            } else {
                None
            }
        })
        .unwrap();
    let at = h.now + 350.0;
    h.handle(at, Event::TimerFired { timer });
    h.collect();
    let r = h.take("order-algo");
    let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    assert_eq!(p["triggerPrice"], "62000");
    assert_eq!(p["orderPrice"], "60900");
    assert_eq!(p["marginMode"], "isolated");
    assert_eq!(p["positionSide"], "long");
    assert_eq!(p["triggerPriceType"], "mark");
    assert_eq!(p["attachAlgoOrders"][0]["slTriggerPriceType"], "mark");
    h.respond(r, r#"{"code":"0","data":{"algoId":"88","code":"0"}}"#);
    assert!(!done(&h));
}
/// A limit resize is a native edit (Sentry ECJ): a refusal leaves the order as it
/// was, never cancelled and gone.
#[test]
fn a_limit_resize_the_venue_refuses_leaves_the_order() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    seed_order(&mut h, "12", "");
    h.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: "12".into(),
            price: Some(61000.0),
            amount: Some(12.0),
        }),
    );
    h.collect();
    assert!(!h.pending.iter().any(|r| r.url.contains("cancel")));
    h.reply(
        "amend-order",
        r#"{"code":"102014","msg":"replacement refused","data":null}"#,
    );
    let error = h
        .actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(safe_cex_engine::Notice::CommandFailed { error, .. }) => Some(error),
            _ => None,
        })
        .expect("a failure");
    assert!(
        !error.message.contains("its replacement was declined"),
        "{}",
        error.message
    );
    assert!(!h.pending.iter().any(|r| r.url.contains("batch-orders")));
    assert_eq!(
        h.e.store().order("12").map(|o| o.status),
        Some(safe_cex_engine::model::OrderStatus::Open)
    );
}

#[test]
fn settings_rejections_preserve_known_leverage() {
    let mut h = Harness::new();
    h.seed();
    h.handle(
        1.0,
        Event::Command(Command::SetLeverage {
            command: 7,
            symbol: "BTCUSDT".into(),
            leverage: 30.0,
            side: None,
        }),
    );
    h.collect();
    h.reply("set-leverage", r#"{"code":"500","msg":"denied"}"#);
    assert!(done(&h));
    assert_eq!(h.e.store().setting("BTCUSDT").unwrap().leverage, 20.0);
}
#[test]
fn legacy_split_sizing_uses_rounded_equal_lots_and_native_remainder() {
    // KNOWN-ISSUE: legacy TS under-allocates (sum 1000.9 of requested 1001); kept for exact TS parity per Sam's decision
    // TS:2199-2220 yields 333.3 * 3 + 1.
    let mut h = Harness::new();
    h.seed();
    place(
        &mut h,
        r#"[{"symbol":"BTCUSDT","type":"market","side":"buy","amount":1001}]"#,
    );
    let r = h.take("batch-orders");
    let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    let sizes = p
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["size"].as_str().unwrap().parse::<f64>().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(sizes, [333.3, 333.3, 333.3, 1.0]);
    assert!(sizes.iter().all(|s| *s <= 500.0));
    let allocated_tenths = sizes
        .iter()
        .map(|size| (size * 10.0).round() as u64)
        .sum::<u64>();
    assert_eq!(allocated_tenths, 10_009);
}
#[test]
fn grouped_normal_batches_keep_their_own_native_receipt_slices() {
    let mut h = Harness::new();
    h.seed();
    let orders: Vec<_> = (0..21).map(|index| serde_json::json!({"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":60000,"clientOrderId":format!("Caller{index}")})).collect();
    place(&mut h, &serde_json::to_string(&orders).unwrap());
    let first = h.take("batch-orders");
    let payload: serde_json::Value = serde_json::from_str(first.body.as_deref().unwrap()).unwrap();
    assert_eq!(payload.as_array().unwrap().len(), 20);
    let first_receipts = h
        .actions
        .iter()
        .find_map(|action| match action {
            Action::Notice(Notice::CommandProgress {
                command: 7,
                receipts,
            }) => Some(receipts),
            _ => None,
        })
        .unwrap();
    assert_eq!(first_receipts.len(), 20);
    assert_eq!(first_receipts[0].identity, "Caller0");
    assert_eq!(first_receipts[19].identity, "Caller19");
    let ack: Vec<_> = (0..20)
        .map(|index| serde_json::json!({"orderId":format!("Accepted{index}"),"code":"0"}))
        .collect();
    h.respond(
        first,
        &serde_json::json!({"code":"0","data":ack}).to_string(),
    );
    let timer = h
        .actions
        .iter()
        .rev()
        .find_map(|action| match action {
            Action::SetTimer { timer, at_ms } if *at_ms == h.now + 350. => Some(*timer),
            _ => None,
        })
        .unwrap();
    let at = h.now + 350.;
    h.handle(at, Event::TimerFired { timer });
    h.collect();
    let second = h.take("batch-orders");
    let payload: serde_json::Value = serde_json::from_str(second.body.as_deref().unwrap()).unwrap();
    assert_eq!(payload.as_array().unwrap().len(), 1);
    assert_eq!(payload[0]["clientOrderId"], "Caller20");
    let second_receipts = h
        .actions
        .iter()
        .rev()
        .find_map(|action| match action {
            Action::Notice(Notice::CommandProgress {
                command: 7,
                receipts,
            }) => Some(receipts),
            _ => None,
        })
        .unwrap();
    assert_eq!(second_receipts.len(), 1);
    assert_eq!(second_receipts[0].symbol, "BTCUSDT");
    assert_eq!(second_receipts[0].identity, "Caller20");
}

#[test]
fn tiny_partial_protection_and_negative_amend_do_not_become_full_position() {
    let mut h = Harness::new();
    h.seed();
    place(
        &mut h,
        r#"[{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0.01,"price":55000}]"#,
    );
    assert!(done(&h));
    assert!(h.pending.is_empty());
    seed_order(&mut h, "12", "");
    h.actions.clear();
    h.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: "12".into(),
            price: None,
            amount: Some(-1.0),
        }),
    );
    h.collect();
    assert!(done(&h));
    assert!(h.pending.is_empty());
}
#[test]
fn full_position_combination_preserves_sibling_trigger_reference() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"index","state":"live"}]}"#);
    place(
        &mut h,
        r#"[{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":55000}]"#,
    );
    h.reply(
        "cancel-tpsl",
        r#"{"code":"0","data":[{"tpslId":"91","code":"0","msg":null}]}"#,
    );
    let timer = h
        .actions
        .iter()
        .rev()
        .find_map(|a| {
            if let Action::SetTimer { timer, at_ms } = a
                && *at_ms == h.now + 1000.0
            {
                Some(*timer)
            } else {
                None
            }
        })
        .unwrap();
    let at = h.now + 1000.0;
    h.handle(at, Event::TimerFired { timer });
    h.collect();
    let r = h.take("order-tpsl");
    let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    assert_eq!(p["size"], "-1");
    assert_eq!(p["tpTriggerPriceType"], "index");
    assert_eq!(p["slTriggerPrice"], "55000");
    h.respond(
        r,
        r#"{"code":"0","data":{"tpslId":"92","code":"0","msg":null}}"#,
    );
    assert!(!done(&h));
}
#[test]
fn cancel_one_combined_leg_recreates_only_its_sibling() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"index","slTriggerPrice":"55000","slOrderPrice":"54900","slTriggerPriceType":"mark","state":"live"}]}"#);
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["91__take_profit".into()],
        }),
    );
    h.collect();
    // The amend is tried first (ruled); a refused amend falls back to this path.
    h.reply(
        "amend-tpsl",
        r#"{"code":"102014","msg":"amend refused","data":null}"#,
    );
    h.reply(
        "cancel-tpsl",
        r#"{"code":"0","data":[{"tpslId":"91","code":"0","msg":null}]}"#,
    );
    let timer = h
        .actions
        .iter()
        .rev()
        .find_map(|a| {
            if let Action::SetTimer { timer, at_ms } = a
                && *at_ms == h.now + 1000.0
            {
                Some(*timer)
            } else {
                None
            }
        })
        .unwrap();
    let at = h.now + 1000.0;
    h.handle(at, Event::TimerFired { timer });
    h.collect();
    let r = h.take("order-tpsl");
    let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    assert!(p.get("tpTriggerPrice").is_none());
    assert_eq!(p["slTriggerPrice"], "55000");
    assert_eq!(p["slTriggerPriceType"], "mark");
    assert_eq!(p["slOrderPrice"], "54900");
}

#[test]
fn normal_amend_preserves_brackets_before_fallback_children_exist() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    seed_order(
        &mut h,
        "12",
        r#", "tpTriggerPrice":"65000", "tpOrderPrice":"64900", "tpTriggerPriceType":"index", "slTriggerPrice":"55000""#,
    );
    h.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: "12".into(),
            price: Some(61000.0),
            amount: Some(12.0),
        }),
    );
    h.collect();
    // A move and resize is one native edit: omitted TP/SL fields stay as they are.
    let r = h.take("amend-order");
    let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    assert_eq!(
        p,
        serde_json::json!({"instId":"BTC-USDT","orderId":"12","newPrice":"61000","newSize":"12"})
    );
    assert!(!h.pending.iter().any(|r| r.url.contains("cancel")));
}
#[test]
fn margin_default_change_preserves_live_position_margin() {
    use safe_cex_engine::model::MarginType;
    let mut h = Harness::new();
    h.seed();
    h.handle(
        1.0,
        Event::Command(Command::SetMarginType {
            command: 7,
            symbol: "BTCUSDT".into(),
            isolated: true,
        }),
    );
    h.collect();
    h.reply(
        "set-margin-mode",
        r#"{"code":"0","data":{"marginMode":"isolated"}}"#,
    );
    assert_eq!(
        h.e.store().positions()[0].margin_type,
        Some(MarginType::Cross)
    );
    assert_eq!(
        h.e.store().setting("BTCUSDT").unwrap().margin_type,
        Some(MarginType::Cross)
    );
}
#[test]
/// W1 interim (RUST_BLOFIN_WRITE_FUNNEL.md): short follows long's Accepted;
/// W2's barrier restores native parallel release.
fn isolated_hedge_leverage_sends_short_after_long_is_accepted() {
    let mut h = Harness::new();
    h.modes();
    h.reply("account/positions", r#"{"code":"0","data":[]}"#);
    h.reply(
        "balances",
        r#"{"code":"0","data":[{"balance":"1000","available":"1000","frozen":"0"}]}"#,
    );
    for path in [
        "orders-pending",
        "orders-tpsl-pending",
        "orders-algo-pending",
    ] {
        h.reply(path, r#"{"code":"0","data":[]}"#);
    }
    h.handle(
        1.0,
        Event::Command(Command::SetMarginType {
            command: 8,
            symbol: "BTCUSDT".into(),
            isolated: true,
        }),
    );
    h.collect();
    h.reply(
        "set-margin-mode",
        r#"{"code":"0","data":{"marginMode":"isolated"}}"#,
    );
    h.handle(
        1.0,
        Event::Command(Command::SetPositionMode {
            command: 9,
            hedged: true,
            symbol: None,
        }),
    );
    h.collect();
    h.reply(
        "set-position-mode",
        r#"{"code":"0","data":{"positionMode":"long_short_mode"}}"#,
    );
    h.handle(
        2.0,
        Event::Command(Command::SetLeverage {
            command: 7,
            symbol: "BTCUSDT".into(),
            leverage: 30.0,
            side: None,
        }),
    );
    h.collect();
    let leg = |h: &Harness| {
        let requests = h
            .pending
            .iter()
            .filter(|r| r.url.ends_with("set-leverage"))
            .collect::<Vec<_>>();
        assert_eq!(requests.len(), 1);
        requests[0].body.clone().unwrap()
    };
    assert!(leg(&h).contains("\"long\""));
    h.reply("set-leverage", r#"{"code":"0","data":{"leverage":"30"}}"#);
    assert!(leg(&h).contains("\"short\""));
    assert_ne!(h.e.store().setting("BTCUSDT").unwrap().leverage, 30.0);
    h.reply("set-leverage", r#"{"code":"0","data":{"leverage":"30"}}"#);
    assert_eq!(h.e.store().setting("BTCUSDT").unwrap().leverage, 30.0);
}

#[test]
/// A size on this edit is refused (guarded_replacement.rs); a price edit keeps the remainder.
fn editing_inline_virtual_protection_preserves_parent_remainder() {
    let mut h = Harness::new();
    h.modes();
    h.reply("account/positions", r#"{"code":"0","data":[]}"#);
    h.reply(
        "balances",
        r#"{"code":"0","data":[{"balance":"1000","available":"1000","frozen":"0"}]}"#,
    );
    h.reply("orders-pending",r#"{"code":"0","data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"4","price":"60000","state":"partially_filled","tpTriggerPrice":"65000","slTriggerPrice":"55000","slTriggerPriceType":"last"}]}"#);
    for path in [
        "orders-pending",
        "orders-tpsl-pending",
        "orders-algo-pending",
    ] {
        h.reply(path, r#"{"code":"0","data":[]}"#);
    }
    fresh_prices(&mut h);
    h.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: "12__take_profit".into(),
            price: Some(66000.0),
            amount: None,
        }),
    );
    h.collect();
    h.reply(
        "cancel-batch-orders",
        r#"{"code":"0","data":[{"orderId":"12","code":"0","msg":null}]}"#,
    );
    let timer = h
        .actions
        .iter()
        .rev()
        .find_map(|a| {
            if let Action::SetTimer { timer, at_ms } = a
                && *at_ms == h.now + 350.0
            {
                Some(*timer)
            } else {
                None
            }
        })
        .unwrap();
    let at = h.now + 350.0;
    h.handle(at, Event::TimerFired { timer });
    h.collect();
    h.reply("order-detail", r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","state":"canceled","filledSize":"4"}}"#);
    let r = h.take("batch-orders");
    let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    assert_eq!(p[0]["size"], "6");
    assert_eq!(p[0]["side"], "buy");
    assert_eq!(p[0]["orderType"], "limit");
    assert_eq!(p[0]["price"], "60000");
    assert_eq!(p[0]["tpTriggerPrice"], "66000");
    assert_eq!(p[0]["attachAlgoOrders"][0]["slTriggerPrice"], "55000");
}

#[test]
fn terminal_rows_cannot_be_amended_or_resurrect_protection() {
    let mut h = Harness::new();
    h.seed();
    seed_order(&mut h, "12", "");
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderId":"12","orderCategory":"normal","orderType":"limit","side":"buy","size":"10","price":"60000","state":"canceled"}]}"#);
    h.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: "12".into(),
            price: Some(61000.0),
            amount: None,
        }),
    );
    h.collect();
    assert!(done(&h));
    assert!(h.pending.is_empty());
    let pair = |state| {
        format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1","state":"{state}"}}]}}"#
        )
    };
    h.ws(&pair("live"));
    h.ws(&pair("canceled"));
    h.handle(
        2.0,
        Event::Command(Command::CancelOrders {
            command: 8,
            ids: vec!["91__take_profit".into()],
        }),
    );
    h.collect();
    assert!(h.pending.is_empty());
    place(
        &mut h,
        r#"[{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":54000}]"#,
    );
    let request = h.take("order-tpsl");
    let payload: serde_json::Value = serde_json::from_str(request.body.as_ref().unwrap()).unwrap();
    assert!(payload.get("tpTriggerPrice").is_none());
    assert_eq!(payload["slTriggerPrice"], "54000");
    assert!(h.pending.is_empty());
}

/// Entry 12, 4/10 filled with TP 65000 and SL 55000: a plain limit's edits are
/// native, but its take-profit edit cancels, reads back and re-places the entry.
fn seed_replaceable(h: &mut Harness) {
    seed_attached_entry(h, 4);
    fresh_prices(h);
}
fn amend_normal(h: &mut Harness) {
    h.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: "12__take_profit".into(),
            price: Some(66000.0),
            amount: None,
        }),
    );
    h.collect();
}
fn resume_cancel(h: &mut Harness) {
    resume_after(h, 350.0);
}
fn resume_after(h: &mut Harness, pause: f64) {
    let timer = h
        .actions
        .iter()
        .rev()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == h.now + pause => Some(*timer),
            _ => None,
        })
        .unwrap();
    let at = h.now + pause;
    h.handle(at, Event::TimerFired { timer });
    h.collect();
}
#[test]
fn already_gone_amend_aborts_without_a_replacement() {
    let mut h = Harness::new();
    h.open_private();
    seed_replaceable(&mut h);
    amend_normal(&mut h);
    h.reply("cancel-batch-orders", r#"{"code":"0","data":[{"orderId":"12","code":"1000","msg":"filled, triggered, canceled or does not exist"}]}"#);
    assert!(done(&h));
    only_reconcile_pending(&h);
}
#[test]
fn already_gone_amend_reports_one_unknown_event() {
    for (code, gone) in [("1000", true), ("102068", true), ("102014", false)] {
        let mut h = Harness::new();
        h.open_private();
        seed_replaceable(&mut h);
        amend_normal(&mut h);
        h.reply(
            "cancel-batch-orders",
            &format!(
                r#"{{"code":"0","data":[{{"orderId":"12","code":"{code}","msg":"filled, triggered, canceled or does not exist"}}]}}"#
            ),
        );
        let failed = h.actions.iter().find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 7, error }) => Some(error),
            _ => None,
        });
        let unknown =
            failed.is_some_and(|error| error.outcome == Some(safe_cex_engine::Outcome::Unknown));
        assert_eq!(unknown, gone, "{code}: {failed:?}");
        let events = h
            .actions
            .iter()
            .filter(|a| {
                matches!(a, Action::Notice(Notice::Event(e)) if e.code == "order.outcome_unknown")
            })
            .count();
        assert_eq!(events, usize::from(unknown), "{code}");
    }
}
#[test]
fn replacement_requires_exact_canceled_detail_with_unchanged_fill_quantity() {
    for detail in [
        r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","state":"canceled","filledSize":"5"}}"#,
        r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","state":"filled","filledSize":"10"}}"#,
        r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"other","state":"canceled","filledSize":"0"}}"#,
        r#"{"code":"0","data":{"instId":"ETH-USDT","orderId":"12","state":"canceled","filledSize":"0"}}"#,
        r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","state":"live","filledSize":"0"}}"#,
        r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","state":"canceled","filledSize":"bad"}}"#,
        r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","state":"canceled"}}"#,
        r#"{"code":"0","data":[]}"#,
        r#"{"code":"500","data":{"instId":"BTC-USDT","orderId":"12","state":"canceled","filledSize":"0"}}"#,
    ] {
        let mut h = Harness::new();
        h.open_private();
        seed_replaceable(&mut h);
        amend_normal(&mut h);
        h.reply(
            "cancel-batch-orders",
            r#"{"code":"0","data":[{"orderId":"12","code":"0"}]}"#,
        );
        resume_cancel(&mut h);
        let request = h.take("order-detail");
        assert_eq!(request.method, safe_cex_engine::Method::Get);
        assert!(
            request
                .url
                .ends_with("order-detail?instId=BTC-USDT&orderId=12")
        );
        assert!(request.body.is_none());
        assert!(
            request
                .headers
                .iter()
                .any(|(name, _)| *name == "ACCESS-SIGN")
        );
        h.respond(request, detail);
        // A detail that may predate the cancel is read twice more before the edit fails.
        for _ in 0..2 {
            if done(&h) {
                break;
            }
            resume_after(&mut h, 500.0);
            h.reply("order-detail", detail);
        }
        assert!(done(&h), "accepted {detail}");
        assert!(h.pending.is_empty());
    }
}
#[test]
fn stable_final_cancel_detail_allows_only_the_remaining_replacement() {
    let mut h = Harness::new();
    h.open_private();
    seed_replaceable(&mut h);
    amend_normal(&mut h);
    h.reply(
        "cancel-batch-orders",
        r#"{"code":"0","data":[{"orderId":"12","code":"0"}]}"#,
    );
    resume_cancel(&mut h);
    h.reply("order-detail", r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","state":"canceled","filledSize":"4"}}"#);
    let r = h.take("batch-orders");
    let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    // The 4 filled stay filled: the 6 left are placed again.
    assert_eq!(p[0]["size"], "6");
    h.respond(r, r#"{"code":"0","data":[{"orderId":"13","code":"0"}]}"#);
    assert!(!done(&h));
}
#[test]
fn filled_stream_during_cancel_pause_aborts_before_the_detail_or_replacement() {
    let mut h = Harness::new();
    h.open_private();
    seed_replaceable(&mut h);
    amend_normal(&mut h);
    h.reply(
        "cancel-batch-orders",
        r#"{"code":"0","data":[{"orderId":"12","code":"0"}]}"#,
    );
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","size":"10","filledSize":"10","averagePrice":"60000","state":"filled"}]}"#);
    resume_cancel(&mut h);
    assert!(done(&h));
    assert!(h.pending.is_empty());
}
#[test]
fn failed_final_detail_read_is_not_retried_and_never_places() {
    let mut h = Harness::new();
    h.open_private();
    seed_replaceable(&mut h);
    amend_normal(&mut h);
    h.reply(
        "cancel-batch-orders",
        r#"{"code":"0","data":[{"orderId":"12","code":"0"}]}"#,
    );
    resume_cancel(&mut h);
    let request = h.take("order-detail");
    h.handle(
        350.0,
        Event::HttpFailed {
            request: request.id,
            error: "read unavailable",
        },
    );
    h.collect();
    assert!(done(&h));
    assert!(h.pending.is_empty());
}

#[test]
fn normal_batches_partition_instrument_and_margin_without_reordering_ids() {
    use safe_cex_engine::{SocketId, TimerId};
    use safe_cex_venue_blofin::Options;
    let mut e = trusted::trusted_engine_with(
        Options::default(),
        Some(trusted::Keys::new("key", "secret", "pass")),
    );
    e.start(0.0);
    let mut h = Harness {
        e,
        pending: vec![],
        requests: vec![],
        actions: vec![],
        failures: vec![],
        private: SocketId(0),
        tick: TimerId(0),
        now: 0.0,
        start: 0.0,
    };
    h.collect_at(0.);
    let mut instruments: serde_json::Value = serde_json::from_str(INSTRUMENT).unwrap();
    let mut eth = instruments["data"][0].clone();
    eth["instId"] = "ETH-USDT".into();
    eth["baseCurrency"] = "ETH".into();
    instruments["data"].as_array_mut().unwrap().push(eth);
    h.reply("instruments", &instruments.to_string());
    h.reply("tickers", r#"{"code":"0","data":[]}"#);
    h.modes();
    h.reply(
        "account/positions",
        &format!(
            r#"{{"code":"0","data":[{POSITION},{}]}}"#,
            POSITION
                .replace("BTC-USDT", "ETH-USDT")
                .replace("\"cross\"", "\"isolated\"")
        ),
    );
    h.reply(
        "balances",
        r#"{"code":"0","data":[{"balance":"1000","available":"1000","frozen":"0"}]}"#,
    );
    for path in [
        "orders-pending",
        "orders-tpsl-pending",
        "orders-algo-pending",
    ] {
        h.reply(path, r#"{"code":"0","data":[]}"#);
    }
    place(
        &mut h,
        r#"[
        {"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":60000,"clientOrderId":"first"},
        {"symbol":"ETHUSDT","type":"limit","side":"buy","amount":1,"price":3000,"clientOrderId":"second"},
        {"symbol":"ETHUSDT","type":"limit","side":"buy","amount":1,"price":2900,"clientOrderId":"third"},
        {"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":59000,"clientOrderId":"fourth"}
    ]"#,
    );
    for (index, (inst, margin, clients, ids)) in [
        ("BTC-USDT", "cross", vec!["first"], vec!["1"]),
        (
            "ETH-USDT",
            "isolated",
            vec!["second", "third"],
            vec!["2", "3"],
        ),
        ("BTC-USDT", "cross", vec!["fourth"], vec!["4"]),
    ]
    .into_iter()
    .enumerate()
    {
        if index > 0 {
            resume_cancel(&mut h);
        }
        let request = h.take("batch-orders");
        let rows: Vec<serde_json::Value> =
            serde_json::from_str(request.body.as_ref().unwrap()).unwrap();
        assert_eq!(rows.len(), clients.len());
        for (row, client) in rows.iter().zip(clients) {
            assert_eq!(row["instId"], inst);
            assert_eq!(row["marginMode"], margin);
            assert_eq!(row["clientOrderId"], client);
        }
        let data: Vec<_> = ids
            .iter()
            .map(|id| serde_json::json!({"orderId":id,"code":"0"}))
            .collect();
        h.respond(
            request,
            &serde_json::json!({"code":"0","data":data}).to_string(),
        );
    }
    assert!(h.actions.iter().any(|a| matches!(a,
        Action::Notice(Notice::CommandDone { command:7, result })
            if result.as_str() == r#"["1","2","3","4"]"#)));
}

#[test]
fn fill_arriving_during_final_detail_read_blocks_a_stale_detail_replacement() {
    let mut h = Harness::new();
    h.open_private();
    seed_replaceable(&mut h);
    amend_normal(&mut h);
    h.reply(
        "cancel-batch-orders",
        r#"{"code":"0","data":[{"orderId":"12","code":"0"}]}"#,
    );
    resume_cancel(&mut h);
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","size":"10","filledSize":"6","averagePrice":"60000","state":"partially_filled"}]}"#);
    h.reply("order-detail", r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","state":"canceled","filledSize":"4"}}"#);
    assert!(done(&h));
    assert!(h.pending.is_empty());
}

#[test]
fn rest_cancel_tombstone_survives_snapshot_then_delayed_live_replay() {
    for reply in [
        r#"{"code":"0","data":[{"orderId":"12","code":"0"}]}"#,
        r#"{"code":"1","data":[{"orderId":"12","code":"1000"}]}"#,
    ] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        seed_order(&mut h, "12", "");
        h.handle(
            1.0,
            Event::Command(Command::CancelOrders {
                command: 7,
                ids: vec!["12".into()],
            }),
        );
        h.collect();
        h.reply("cancel-batch-orders", reply);
        assert!(!done(&h));
        h.handle(10_000.0, Event::TimerFired { timer: h.tick });
        h.collect();
        h.reply("account/positions", r#"{"code":"0","data":[]}"#);
        h.reply("balances", r#"{"code":"0","data":[]}"#);
        for path in [
            "orders-pending",
            "orders-tpsl-pending",
            "orders-algo-pending",
        ] {
            h.reply(path, r#"{"code":"0","data":[]}"#);
        }
        assert!(h.e.store().order("12").is_none());
        seed_order(&mut h, "12", "");
        assert!(h.e.store().order("12").is_none());
    }
}

#[test]
fn successful_cancel_ack_cannot_downgrade_an_intervening_filled_status() {
    use safe_cex_engine::model::OrderStatus;
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    seed_order(&mut h, "12", "");
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["12".into()],
        }),
    );
    h.collect();
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","size":"10","filledSize":"10","averagePrice":"60000","state":"filled"}]}"#);
    h.reply(
        "cancel-batch-orders",
        r#"{"code":"0","data":[{"orderId":"12","code":"0"}]}"#,
    );
    assert_eq!(h.e.store().order("12").unwrap().status, OrderStatus::Closed);
}

#[test]
fn cancel_symbol_includes_ack_before_private_or_rest_order_arrives() {
    let mut h = Harness::new();
    h.seed();
    place(
        &mut h,
        r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":60000,"clientOrderId":"Pending1"}]"#,
    );
    h.reply(
        "batch-orders",
        r#"{"code":"0","data":[{"orderId":"ack-only","code":"0","msg":"success"}]}"#,
    );
    assert!(h.e.store().orders().is_empty());
    h.handle(
        2.,
        Event::Command(Command::CancelSymbolOrders {
            command: 8,
            symbol: "BTCUSDT".into(),
        }),
    );
    h.collect();
    let cancel = h.take("cancel-batch-orders");
    let payload: serde_json::Value = serde_json::from_str(cancel.body.as_deref().unwrap()).unwrap();
    assert_eq!(payload[0]["orderId"], "ack-only");
    assert_eq!(payload[0]["instId"], "BTC-USDT");
    h.respond(
        cancel,
        r#"{"code":"0","data":[{"orderId":"ack-only","code":"0"}]}"#,
    );
    assert!(h.actions.iter().any(|a| matches!(
        a,
        Action::Notice(Notice::CommandDone {
            command: 8,
            result: _
        })
    )));
}

#[test]
fn retained_protective_and_trigger_orders_keep_their_cancel_family() {
    for (kind, trigger, place_path, cancel_path, id_field) in [
        ("stop_market", "", "order-tpsl", "cancel-tpsl", "tpslId"),
        (
            "conditional",
            ",\"triggerPrice\":61000",
            "order-algo",
            "cancel-algo",
            "algoId",
        ),
    ] {
        for bad_ack in [
            r#"{"code":"0","data":[]}"#,
            r#"{"code":"0","data":[{"orderId":"retained","code":"0"}]}"#,
        ] {
            let mut h = Harness::new();
            h.seed();
            place(
                &mut h,
                &format!(
                    r#"[{{"symbol":"BTCUSDT","type":"{kind}","side":"sell","amount":1,"price":60000{trigger}}}]"#
                ),
            );
            let placed = h.take(place_path);
            h.respond(
                placed,
                &format!(r#"{{"code":"0","data":{{"{id_field}":"retained","code":"0"}}}}"#),
            );
            assert!(h.e.store().orders().is_empty());
            h.handle(
                2.,
                Event::Command(Command::CancelSymbolOrders {
                    command: 8,
                    symbol: "BTCUSDT".into(),
                }),
            );
            h.collect();
            let cancel = h.take(cancel_path);
            let payload: serde_json::Value =
                serde_json::from_str(cancel.body.as_deref().unwrap()).unwrap();
            let row = if kind == "conditional" {
                &payload
            } else {
                &payload[0]
            };
            assert_eq!(row[id_field], "retained");
            assert_eq!(row["instId"], "BTC-USDT");
            h.respond(cancel, bad_ack);
            assert!(
                h.actions
                    .iter()
                    .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 8, .. })))
            );
            h.handle(
                3.,
                Event::Command(Command::CancelSymbolOrders {
                    command: 9,
                    symbol: "BTCUSDT".into(),
                }),
            );
            h.collect();
            let cancel = h.take(cancel_path);
            h.respond(
                cancel,
                &format!(r#"{{"code":"0","data":[{{"{id_field}":"retained","code":"0"}}]}}"#),
            );
            assert!(h.actions.iter().any(|a| matches!(
                a,
                Action::Notice(Notice::CommandDone {
                    command: 9,
                    result: _
                })
            )));
        }
    }
}

#[test]
fn ambiguous_placement_ack_cannot_authorize_empty_cancel_all_success() {
    let mut h = Harness::new();
    h.seed();
    place(
        &mut h,
        r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":60000}]"#,
    );
    h.reply("batch-orders", r#"{"code":"0","data":[]}"#);
    assert!(done(&h));
    h.handle(
        2.,
        Event::Command(Command::CancelSymbolOrders {
            command: 8,
            symbol: "BTCUSDT".into(),
        }),
    );
    h.collect();
    assert!(
        h.actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 8, .. }))),
        "successful empty ACK does not prove placement absence"
    );
}

#[test]
fn cancellation_missing_from_store_errors_before_any_write_even_in_a_mixed_batch() {
    use safe_cex_engine::model::{Order, OrderSide, OrderStatus, OrderType};
    use safe_cex_engine::{Action, Notice};
    for mixed in [false, true] {
        let mut h = Harness::new();
        h.seed();
        h.e.store_mut().set_orders(vec![Order {
            id: "123".into(),
            parent_id: None,
            status: OrderStatus::Open,
            symbol: "BTCUSDT".into(),
            kind: OrderType::Limit,
            side: OrderSide::Buy,
            price: 90.0,
            amount: 1.0,
            filled: 0.0,
            remaining: 1.0,
            reduce_only: false,
            close: None,
            client_order_id: None,
            time_in_force: None,
            last_update: 0.0,
            trigger_type: None,
            take_profit: None,
            stop_loss: None,
            extra: None,
        }]);
        h.e.drain_actions().for_each(drop);
        h.handle(
            2000.0,
            Event::Command(Command::CancelOrders {
                command: 991,
                ids: if mixed {
                    vec!["123".into(), "456".into()]
                } else {
                    vec!["456".into()]
                },
            }),
        );
        let actions = h.e.drain_actions().collect::<Vec<_>>();
        assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
        assert!(
            actions.iter().any(|a| matches!(
                a,
                Action::Notice(Notice::CommandFailed { command: 991, error })
                    if error.message.contains("456") && error.message.contains("isn’t among your open orders")
                        && error.outcome == Some(safe_cex_engine::Outcome::NotSent)
            )),
            "missing cancellation error: {actions:?}"
        );
        assert_eq!(h.e.store().order("123").unwrap().status, OrderStatus::Open);
    }
}

#[test]
fn broker_payload_gate_covers_normal_trigger_and_protective_orders_without_rewriting_ids() {
    for attributed in [false, true] {
        for (raw, endpoint) in [
            (
                r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":50000,"clientOrderId":"Caller123"}]"#,
                "batch-orders",
            ),
            (
                r#"[{"symbol":"BTCUSDT","type":"conditional","side":"buy","amount":1,"price":50000,"triggerPrice":51000}]"#,
                "order-algo",
            ),
            (
                r#"[{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":1,"price":40000}]"#,
                "order-tpsl",
            ),
        ] {
            let mut h = Harness::with_broker_attribution(attributed);
            h.seed();
            place(&mut h, raw);
            let request = h.take(endpoint);
            let body: serde_json::Value =
                serde_json::from_str(request.body.as_ref().unwrap()).unwrap();
            let row = body.as_array().map_or(&body, |rows| &rows[0]);
            if attributed {
                assert_eq!(row["brokerId"], "b3cdedc0a20880ba");
            } else {
                assert!(row.get("brokerId").is_none());
            }
            let client = row["clientOrderId"].as_str().unwrap();
            if raw.contains("Caller123") {
                assert_eq!(client, "Caller123");
            } else {
                assert!(client.starts_with("b3cdedc0a20880ba"));
                assert_eq!(client.len(), 32);
            }
        }
    }
}

/// TEAL-634: an account's own BrokerID replaces only the payload `brokerId`. Minted client
/// order IDs keep the default prefix on every order kind, because own-order recognition and
/// ownership tags read it, and an invalid BrokerID sends the default.
#[test]
fn account_broker_id_changes_the_payload_broker_id_and_never_the_client_order_id_prefix() {
    const DEFAULT: &str = "b3cdedc0a20880ba";
    const AFFILIATE: &str = "SyntheticAffil02";
    let too_long = "A".repeat(33);
    for (attributed, configured, expected) in [
        (true, AFFILIATE, Some(AFFILIATE)),
        (true, "", Some(DEFAULT)),
        (true, "bad-broker", Some(DEFAULT)),
        (true, too_long.as_str(), Some(DEFAULT)),
        (false, AFFILIATE, None),
    ] {
        for (raw, endpoint) in [
            (
                r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":50000}]"#,
                "batch-orders",
            ),
            (
                r#"[{"symbol":"BTCUSDT","type":"conditional","side":"buy","amount":1,"price":50000,"triggerPrice":51000}]"#,
                "order-algo",
            ),
            (
                r#"[{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":1,"price":40000}]"#,
                "order-tpsl",
            ),
        ] {
            let mut h = Harness::with_broker_id(attributed, configured);
            h.seed();
            place(&mut h, raw);
            let request = h.take(endpoint);
            let body: serde_json::Value =
                serde_json::from_str(request.body.as_ref().unwrap()).unwrap();
            let row = body.as_array().map_or(&body, |rows| &rows[0]);
            assert_eq!(
                row.get("brokerId").and_then(|id| id.as_str()),
                expected,
                "{configured:?} on {endpoint}"
            );
            let client = row["clientOrderId"].as_str().unwrap();
            assert!(client.starts_with(DEFAULT), "{client} on {endpoint}");
            assert_eq!(client.len(), 32);
        }
    }
}

#[test]
fn mixed_unknown_cancel_keeps_ack_route_and_sends_no_partial_write() {
    for cached_first in [false, true] {
        let mut h = Harness::new();
        h.seed();
        place(
            &mut h,
            r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":60000,"clientOrderId":"Pending1"}]"#,
        );
        h.reply(
            "batch-orders",
            r#"{"code":"0","data":[{"orderId":"ack-only","code":"0","msg":"success"}]}"#,
        );
        assert!(h.e.store().orders().is_empty());
        h.handle(
            2.,
            Event::Command(Command::CancelOrders {
                command: 991,
                ids: if cached_first {
                    vec!["ack-only".into(), "missing".into()]
                } else {
                    vec!["missing".into(), "ack-only".into()]
                },
            }),
        );
        h.collect();
        assert!(
            h.pending
                .iter()
                .all(|request| request.method == safe_cex_engine::Method::Get)
        );
        assert!(h.actions.iter().any(|action| matches!(
            action,
            Action::Notice(Notice::CommandFailed { command: 991, error })
                if error.legacy_text().contains("missing") && error.legacy_text().contains("isn’t among your open orders")
        )));
        h.handle(
            3.,
            Event::Command(Command::CancelOrders {
                command: 992,
                ids: vec!["ack-only".into()],
            }),
        );
        h.collect();
        let cancel = h.take("cancel-batch-orders");
        let payload: serde_json::Value =
            serde_json::from_str(cancel.body.as_deref().unwrap()).unwrap();
        assert_eq!(payload[0]["orderId"], "ack-only");
        assert_eq!(payload[0]["instId"], "BTC-USDT");
        h.respond(
            cancel,
            r#"{"code":"0","data":[{"orderId":"ack-only","code":"0"}]}"#,
        );
        assert!(h.actions.iter().any(|action| matches!(
            action,
            Action::Notice(Notice::CommandDone {
                command: 992,
                result: _
            })
        )));
    }
}

#[test]
fn invalid_dynamic_leverage_limits_reject_without_native_write() {
    for (min, max) in [
        (30.0, 20.0),
        (f64::NAN, 20.0),
        (1.0, 0.0),
        (1.0, f64::INFINITY),
    ] {
        let mut h = Harness::new();
        h.seed();
        h.pending.clear();
        h.actions.clear();
        h.e.store_mut().update_markets(|market| {
            market.limits.leverage.min = min;
            market.limits.leverage.max = max;
        });
        h.handle(
            1.0,
            Event::Command(Command::SetLeverage {
                command: 99,
                symbol: "BTCUSDT".into(),
                leverage: 5.0,
                side: None,
            }),
        );
        h.collect();
        assert!(h.pending.is_empty());
        assert!(h.actions.iter().any(|action| matches!(action, Action::Notice(Notice::CommandFailed { command: 99, error }) if error.legacy_text().contains("leverage limits"))));
    }
}

#[test]
fn closed_position_restores_account_margin_default_before_next_order() {
    use safe_cex_engine::model::MarginType;
    // Empty snapshots and explicit zero rows are both valid closure signals.
    for rest in [false, true] {
        for explicit_zero in [false, true] {
            let mut h = Harness::new();
            h.open_private();
            h.seed();
            h.handle(
                1.0,
                Event::Command(Command::SetMarginType {
                    command: 8,
                    symbol: "BTCUSDT".into(),
                    isolated: true,
                }),
            );
            h.collect();
            h.reply("set-margin-mode", r#"{"code":"0","data":{}}"#);
            assert_eq!(
                h.e.store().positions()[0].margin_type,
                Some(MarginType::Cross)
            );
            let data = if explicit_zero {
                format!(
                    "[{}]",
                    POSITION.replace("\"positions\":\"4\"", "\"positions\":\"0\"")
                )
            } else {
                "[]".into()
            };
            if rest {
                h.reply(
                    "account/positions",
                    &format!(r#"{{"code":"0","data":{data}}}"#),
                );
                h.reply(
                    "balances",
                    r#"{"code":"0","data":[{"balance":"1000","available":"1000","frozen":"0"}]}"#,
                );
            } else {
                h.ws(&format!(
                    r#"{{"arg":{{"channel":"positions"}},"data":{data}}}"#
                ));
            }
            assert!(h.e.store().positions().is_empty());
            let setting = h.e.store().setting("BTCUSDT").unwrap();
            assert_eq!(
                setting.margin_type,
                Some(MarginType::Isolated),
                "rest={rest}, zero={explicit_zero}"
            );
            assert_eq!(setting.leverage, 20.0);
            place(
                &mut h,
                r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":60000}]"#,
            );
            let request = h.take("batch-orders");
            let payload: serde_json::Value =
                serde_json::from_str(request.body.as_ref().unwrap()).unwrap();
            assert_eq!(payload[0]["marginMode"], "isolated");
        }
    }
}

#[test]
fn trading_failures_are_classified_without_changing_their_text() {
    use safe_cex_engine::{ErrorKind, Outcome, Response};
    let market = r#"[{"symbol":"BTCUSDT","type":"market","side":"buy","amount":1}]"#;
    let mut h = Harness::new();
    h.seed();
    place(&mut h, market);
    let r = h.take("batch-orders");
    h.handle(
        2.0,
        Event::HttpFailed {
            request: r.id,
            error: "response lost",
        },
    );
    h.collect();
    assert_eq!(h.failures[0].outcome, Some(Outcome::Unknown));
    assert_eq!(h.failures[0].kind, Some(ErrorKind::Network));

    // D-a: a documented row code is a typed refusal; a 5xx or an unproven
    // acknowledgement carries the shared projection's kind. Text is unchanged.
    for (status, body, kind, outcome) in [
        (
            502,
            "Bad Gateway",
            Some(ErrorKind::VenueUnavailable),
            Some(Outcome::Unknown),
        ),
        (
            429,
            "{}",
            Some(ErrorKind::RateLimited),
            Some(Outcome::Unknown),
        ),
        (
            200,
            r#"{"code":"1","msg":"","data":[{"orderId":"","code":"103003","msg":"Insufficient balance"}]}"#,
            Some(ErrorKind::Rejected),
            Some(Outcome::Rejected),
        ),
        (
            200,
            r#"{"code":"1","msg":"","data":[{"orderId":"","code":"102002","msg":"Duplicate customized order ID"}]}"#,
            None,
            Some(Outcome::Unknown),
        ),
        (
            200,
            r#"{"code":"1","msg":"","data":[{"orderId":"","code":"150003","msg":"clientId already exist"}]}"#,
            None,
            Some(Outcome::Unknown),
        ),
        (
            200,
            r#"{"code":"1","msg":"","data":[{"orderId":"","code":"152030","msg":"Duplicated clientId."}]}"#,
            None,
            Some(Outcome::Unknown),
        ),
        (
            200,
            r#"{"code":"0","msg":"","data":[{"orderId":"9","msg":"Order placed successfully"}]}"#,
            Some(ErrorKind::Internal),
            Some(Outcome::Unknown),
        ),
        (
            200,
            r#"{"code":"0","msg":"","data":[]}"#,
            Some(ErrorKind::Internal),
            Some(Outcome::Unknown),
        ),
    ] {
        let mut h = Harness::new();
        h.seed();
        place(&mut h, market);
        let r = h.take("batch-orders");
        h.handle(
            2.0,
            Event::HttpResponse {
                request: r.id,
                response: Response {
                    status,
                    headers: "",
                    body,
                },
            },
        );
        h.collect();
        let [error] = h.failures.as_slice() else {
            panic!("{status} {body}: {:?}", h.failures);
        };
        assert_eq!(
            (error.kind, error.outcome),
            (kind, outcome),
            "{status} {body}: {}",
            error.message
        );
    }
}

#[test]
fn attached_take_profit_and_stop_loss_are_rounded_to_the_price_tick() {
    let mut h = Harness::new();
    h.seed();
    place(
        &mut h,
        r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":60000,"takeProfit":65000.04,"stopLoss":55000.06}]"#,
    );
    let r = h.take("batch-orders");
    let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    let attached = &p[0]["attachAlgoOrders"][0];
    assert_eq!(attached["tpTriggerPrice"], "65000");
    assert_eq!(attached["slTriggerPrice"], "55000.1");
}

#[test]
fn attached_trigger_that_rounds_to_zero_is_refused_before_any_write() {
    let mut h = Harness::new();
    h.seed();
    place(
        &mut h,
        r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":60000,"stopLoss":0.04}]"#,
    );
    assert!(h.pending.is_empty());
    assert!(done(&h));
}

#[test]
fn multi_position_mode_refusal_explains_how_to_continue() {
    for reply in [
        r#"{"code":"102143","msg":"position selection required","data":[]}"#,
        r#"{"code":"0","data":[{"orderId":"","code":"102143","msg":"position selection required"}]}"#,
    ] {
        let mut h = Harness::new();
        h.seed();
        place(
            &mut h,
            r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":60000}]"#,
        );
        let r = h.take("batch-orders");
        h.respond(r, reply);
        let error = h.failures.last().expect("placement refused");
        assert!(
            error
                .message
                .contains("Turn off Multi-Position mode on BloFin")
        );
        assert_ne!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    }
}

#[test]
fn margin_type_change_warns_while_orders_are_open() {
    for open in [false, true] {
        let mut h = Harness::new();
        h.open_private();
        h.modes();
        h.reply("account/positions", r#"{"code":"0","data":[]}"#);
        h.reply(
            "balances",
            r#"{"code":"0","data":[{"currency":"USDT","balance":"1000","available":"1000","frozen":"0"}]}"#,
        );
        for path in [
            "orders-pending",
            "orders-tpsl-pending",
            "orders-algo-pending",
        ] {
            h.reply(path, r#"{"code":"0","data":[]}"#);
        }
        if open {
            seed_order(&mut h, "1", "");
        }
        h.handle(
            1.0,
            Event::Command(Command::SetMarginType {
                command: 7,
                symbol: "BTCUSDT".into(),
                isolated: true,
            }),
        );
        h.collect();
        assert_eq!(margin_warned(&h), open);
        assert!(h.pending.iter().any(|r| r.url.contains("set-margin-mode")));
    }
}

#[test]
fn margin_type_change_warns_while_a_position_is_open() {
    let mut h = Harness::new();
    h.seed();
    assert!(h.e.store().positions().iter().any(|p| p.contracts > 0.0));
    h.handle(
        1.0,
        Event::Command(Command::SetMarginType {
            command: 7,
            symbol: "BTCUSDT".into(),
            isolated: true,
        }),
    );
    h.collect();
    assert!(margin_warned(&h));
}

fn margin_warned(h: &Harness) -> bool {
    h.actions.iter().any(|a| {
        matches!(
            a,
            Action::Notice(Notice::Event(event))
                if event.level == safe_cex_engine::Level::Error
                    && event.message.starts_with("Changing margin type with open positions / orders")
        )
    })
}

#[test]
fn multi_position_mode_refusal_of_a_protective_order_is_explained() {
    let mut h = Harness::new();
    h.seed();
    place(
        &mut h,
        r#"[{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":55000}]"#,
    );
    let r = h.take("order-tpsl");
    h.respond(
        r,
        r#"{"code":"102143","msg":"position selection required","data":null}"#,
    );
    let error = h.failures.last().expect("placement refused");
    assert!(
        error
            .message
            .contains("Turn off Multi-Position mode on BloFin")
    );
}

#[test]
fn a_size_amend_of_a_partly_filled_order_treats_the_size_as_the_new_total() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    seed_order(&mut h, "12", r#", "filledSize":"4""#);
    h.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: "12".into(),
            price: None,
            amount: Some(9.0),
        }),
    );
    h.collect();
    // amend-order's newSize is the new total, fills included.
    let r = h.take("amend-order");
    let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    assert_eq!(p["newSize"], "9");
    assert!(!h.pending.iter().any(|r| r.url.contains("cancel")));
}

// deaws2's live body.
#[test]
fn a_partly_succeeded_cancel_envelope_stops_but_retains_applied_facts() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    seed_order(&mut h, "1000171264712", "");
    seed_order(&mut h, "1000171264711", "");
    h.handle(
        1.0,
        Event::Command(Command::CancelSymbolOrders {
            command: 7,
            symbol: "BTCUSDT".into(),
        }),
    );
    h.collect();
    h.reply("cancel-batch-orders", r#"{"code":"2","msg":"Batch operation partially succeeded.","data":[{"orderId":"1000171264712","clientOrderId":"","msg":"Cancel failed as the order has been filled, triggered, canceled or does not exist.","code":"1000"},{"orderId":"1000171264711","clientOrderId":"x","msg":"Order canceled","code":"0"}]}"#);
    // TS:2445-2463 treats every non-gone row under envelope 2 as a real failure.
    assert!(done(&h));
    let error = h.failures.last().unwrap();
    assert!(
        error
            .partial
            .as_ref()
            .is_none_or(|partial| partial.order_ids.is_empty())
    );
    assert!(error.elements.as_ref().unwrap().iter().all(|row| matches!(
        row.result,
        safe_cex_engine::write_plan::ElementResult::Applied { .. }
    )));
    assert!(h.e.store().order("1000171264712").is_none());
}

/// AGT-46: reduce-only stop-market and stop-limit triggers were refused as an
/// opening shape. They place on order-algo with `reduceOnly: "true"`.
#[test]
fn reduce_only_conditional_stop_market_and_stop_limit_place_on_order_algo() {
    use safe_cex_engine::model::OrderType;
    for (limit, order_price) in [("", "-1"), (r#","price":54900"#, "54900")] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        place(
            &mut h,
            &format!(
                r#"[{{"symbol":"BTCUSDT","type":"conditional","side":"sell","amount":1,"triggerPrice":55000,"reduceOnly":true{limit}}}]"#
            ),
        );
        assert!(h.failures.is_empty(), "{order_price}: {:?}", h.failures);
        let request = h.take("order-algo");
        let body: serde_json::Value = serde_json::from_str(request.body.as_ref().unwrap()).unwrap();
        assert_eq!(body["orderType"], "trigger");
        assert_eq!(body["reduceOnly"], "true");
        assert_eq!(body["side"], "sell");
        assert_eq!(body["positionSide"], "net");
        assert_eq!(body["triggerPrice"], "55000");
        assert_eq!(body["triggerPriceType"], "last");
        assert_eq!(body["orderPrice"], order_price);
        assert_eq!(body["size"], "1");
        h.respond(
            request,
            r#"{"code":"0","data":{"algoId":"501","code":"0"}}"#,
        );
        assert!(!done(&h), "{order_price}: {:?}", h.failures);
        h.ws(&format!(r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","algoId":"501","orderType":"trigger","side":"sell","size":"1","triggerPrice":"55000","orderPrice":"{order_price}","triggerPriceType":"last","marginMode":"cross","positionSide":"net","reduceOnly":"true","state":"live"}}]}}"#));
        let order =
            h.e.store()
                .order("501")
                .expect("reduce-only trigger is listed");
        assert_eq!(order.kind, OrderType::Conditional);
        assert!(order.reduce_only);
        assert_eq!(order.price, 55000.0);
    }
}

#[test]
fn opening_triggers_still_validate_their_shape() {
    let mut h = Harness::new();
    h.seed();
    place(
        &mut h,
        r#"[{"symbol":"BTCUSDT","type":"conditional","side":"buy","amount":1,"triggerPrice":61000}]"#,
    );
    let request = h.take("order-algo");
    let body: serde_json::Value = serde_json::from_str(request.body.as_ref().unwrap()).unwrap();
    assert!(body.get("reduceOnly").is_none());
    assert_eq!(body["orderPrice"], "-1");
    for refused in [
        r#"[{"symbol":"BTCUSDT","type":"conditional","side":"buy","amount":1,"triggerPrice":61000,"close":true}]"#,
        r#"[{"symbol":"BTCUSDT","type":"conditional","side":"buy","amount":1,"triggerPrice":61000,"timeInForce":"ImmediateOrCancel"}]"#,
        r#"[{"symbol":"BTCUSDT","type":"conditional","side":"buy","amount":1}]"#,
        r#"[{"symbol":"BTCUSDT","type":"conditional","side":"sell","amount":1,"reduceOnly":true}]"#,
    ] {
        let mut h = Harness::new();
        h.seed();
        place(&mut h, refused);
        assert!(done(&h), "{refused}");
        assert!(
            !h.pending.iter().any(|r| r.url.contains("order-algo")),
            "{refused}"
        );
    }
}

#[test]
fn adding_or_removing_a_whole_position_take_profit_keeps_an_unknown_source_stop_intact() {
    for removing in [false, true] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        let tp = if removing {
            r#","tpTriggerPrice":"65000","tpTriggerPriceType":"mark""#
        } else {
            ""
        };
        h.ws(&format!(r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","state":"live"{tp}}}]}}"#));
        h.requests.clear();
        if removing {
            h.handle(
                1.0,
                Event::Command(Command::CancelOrders {
                    command: 7,
                    ids: vec!["91__take_profit".into()],
                }),
            );
            h.collect();
        } else {
            place(
                &mut h,
                r#"[{"symbol":"BTCUSDT","type":"take_profit_market","side":"sell","amount":0,"price":65000}]"#,
            );
        }
        if removing {
            h.reply(
                "amend-tpsl",
                r#"{"code":"102014","msg":"amend refused","data":null}"#,
            );
            assert!(
                h.requests
                    .iter()
                    .all(|(method, path)| *method == Method::Get || path.contains("amend-tpsl"))
            );
        } else {
            assert!(h.requests.iter().all(|(method, _)| *method == Method::Get));
            assert!(
                h.failures
                    .last()
                    .unwrap()
                    .message
                    .contains("stop-loss trigger source")
            );
        }
        assert!(h.e.store().order("91__stop_loss").is_some());
    }
}

#[test]
fn native_tp_removal_is_proven_by_its_kept_stop_and_closes_nothing() {
    use safe_cex_engine::model::OrderStatus;
    // As on master, whatever the read shows for the take profit, the kept stop proves the
    // removal, and the take profit waits for the census.
    for (tp, state, size) in [
        ("", "live", "null"),
        (r#","tpTriggerPrice":"65000""#, "live", "null"),
        (r#","tpTriggerPrice":"malformed""#, "live", "null"),
        (r#","tpTriggerPrice":null,"algoId":"other""#, "live", "null"),
        (
            r#","tpTriggerPrice":null,"clientOrderId":"foreign""#,
            "live",
            "null",
        ),
        (r#","tpTriggerPrice":"0""#, "live", "null"),
        (r#","tpTriggerPrice":null"#, "live", "null"),
        (r#","tpTriggerPrice":null"#, "effective", "null"),
        (r#","tpTriggerPrice":null"#, "live", "4"),
    ] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","algoId":"original","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"}]}"#);
        h.handle(
            1.0,
            Event::Command(Command::CancelOrders {
                command: 7,
                ids: vec!["91__take_profit".into()],
            }),
        );
        h.collect();
        h.reply(
            "amend-tpsl",
            r#"{"code":"0","data":{"tpslId":"91","code":"0"}}"#,
        );
        assert_eq!(
            h.e.store().order("91__take_profit").unwrap().status,
            OrderStatus::Open
        );
        h.reply("orders-tpsl-pending", &format!(r#"{{"code":"0","data":[{{"tpslId":"91","instId":"BTC-USDT","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"{state}","size":{size}{tp}}}]}}"#));
        assert_eq!(
            h.e.store().order("91__take_profit").unwrap().status,
            OrderStatus::Open
        );
        assert!(
            h.failures.is_empty(),
            "{tp} {state} {size}: {:?}",
            h.failures
        );
        assert!(
            h.requests
                .iter()
                .all(|(method, path)| { *method == Method::Get || path.contains("amend-tpsl") })
        );
    }
}

#[test]
fn refused_tp_removal_preserves_a_stop_that_changed_in_flight() {
    for (reference, size) in [("last", "-1"), ("mark", "4")] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        let frame = |reference, size| {
            format!(
                r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"{size}","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slTriggerPriceType":"{reference}","tpTriggerPrice":"65000","state":"live"}}]}}"#
            )
        };
        h.ws(&frame("mark", "-1"));
        h.requests.clear();
        h.handle(
            1.0,
            Event::Command(Command::CancelOrders {
                command: 7,
                ids: vec!["91__take_profit".into()],
            }),
        );
        h.collect();
        h.ws(&frame(reference, size));
        h.reply(
            "amend-tpsl",
            r#"{"code":"102014","msg":"amend refused","data":null}"#,
        );
        assert!(
            h.requests
                .iter()
                .all(|(method, path)| { *method == Method::Get || path.contains("amend-tpsl") })
        );
        use safe_cex_engine::model::{OrderStatus, StopTriggerType};
        let stop = h.e.store().order("91__stop_loss").unwrap();
        assert_eq!(stop.status, OrderStatus::Open);
        let extra = stop.extra.as_ref().unwrap();
        assert_eq!(
            extra.sl_trigger_type,
            Some(if reference == "mark" {
                StopTriggerType::MarkPrice
            } else {
                StopTriggerType::LastPrice
            })
        );
        assert_eq!(extra.remaining_native, Some(size.parse().unwrap()));
    }
}

#[test]
fn conflicting_census_row_does_not_release_the_stored_markets_write_fence() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    seed_order(&mut h, "12", "");
    let placement = r#"[{"symbol":"BTCUSDT","type":"market","side":"buy","amount":1}]"#;
    place(&mut h, placement);
    h.reply(
        "batch-orders",
        r#"{"code":"","msg":"internal failure","data":[]}"#,
    );
    assert_eq!(
        h.failures.last().unwrap().outcome,
        Some(safe_cex_engine::Outcome::Unknown)
    );
    h.reply("orders-pending", r#"{"code":"0","data":[{"instId":"UNKNOWN-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","size":"1","price":"1","state":"canceled"}]}"#);
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    assert!(h.e.store().order("12").is_some());
    h.requests.clear();
    place(&mut h, placement);
    assert!(h.requests.iter().all(|(method, _)| *method == Method::Get));
}

#[test]
fn tp_removal_fallback_rechecks_size_at_http_release() {
    for changed in [true, false] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        let bracket = r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"4","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"}]}"#;
        h.ws(bracket);
        h.handle(
            1.0,
            Event::Command(Command::CancelOrders {
                command: 7,
                ids: vec!["91__take_profit".into()],
            }),
        );
        h.collect();
        let amend = h.take("amend-tpsl");
        h.handle(
            h.now,
            Event::HttpResponse {
                request: amend.id,
                response: safe_cex_engine::Response {
                    status: 200,
                    headers: "",
                    body: r#"{"code":"102014","msg":"amend refused","data":null}"#,
                },
            },
        );
        if changed {
            h.ws(&bracket.replace(r#""size":"4""#, r#""size":"5""#));
        } else {
            h.ws(bracket);
        }
        // The unchanged control releases the fallback cancel; a changed size ends the command.
        assert_eq!(
            h.requests
                .iter()
                .any(|(_, path)| path.contains("cancel-tpsl")),
            !changed
        );
        if changed {
            assert_eq!(h.e.store().order("91__stop_loss").unwrap().amount, 0.005);
            let error = h.failures.last().expect("command 7 ends");
            assert!(error.message.contains("amend refused"), "{}", error.message);
            assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
        } else {
            assert!(h.failures.is_empty());
        }
    }
}

#[test]
fn multi_id_cancel_rechecks_survivor_size_and_position_at_release() {
    let bracket = r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"4","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"}]}"#;
    for (field, change) in [
        (r#""size":"4""#, r#""size":"5""#),
        (r#""positionSide":"net""#, r#""positionSide":"long""#),
        (r#""marginMode":"cross""#, r#""marginMode":"isolated""#),
        ("", ""),
    ] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        h.ws(bracket);
        h.ws(&bracket.replace("91", "92"));
        h.handle(
            1.0,
            Event::Command(Command::CancelOrders {
                command: 7,
                ids: vec!["91__take_profit".into(), "92__take_profit".into()],
            }),
        );
        if field.is_empty() {
            h.collect();
        } else {
            h.ws(&bracket.replace(field, change));
        }
        assert_eq!(
            h.requests
                .iter()
                .any(|(_, path)| path.contains("cancel-tpsl")),
            field.is_empty(),
            "{field}"
        );
        if field.is_empty() {
            assert!(h.failures.is_empty());
        } else {
            assert!(
                h.actions.iter().any(|a| matches!(
                    a,
                    Action::Notice(Notice::CommandFailed { command: 7, error })
                        if error.message.contains("protection changed")
                )),
                "{field}"
            );
        }
    }
}

#[test]
fn later_cancel_failure_preserves_stops_from_confirmed_earlier_chunk() {
    for veto in [true, false] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        let frame = |id, size| {
            format!(
                r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","tpslId":"{id}","side":"sell","size":"{size}","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"}}]}}"#
            )
        };
        for id in 100..111 {
            h.ws(&frame(id, 4));
        }
        h.handle(
            1.0,
            Event::Command(Command::CancelOrders {
                command: 7,
                ids: (100..111).map(|id| format!("{id}__take_profit")).collect(),
            }),
        );
        h.collect();
        let first = h.take("cancel-tpsl");
        let canceled: Vec<serde_json::Value> =
            serde_json::from_str(first.body.as_deref().unwrap()).unwrap();
        assert_eq!(canceled.len(), 10);
        assert_eq!(canceled[0]["tpslId"], "100");
        assert_eq!(canceled[9]["tpslId"], "109");
        let replies: Vec<_> = (100..110)
            .map(|id| serde_json::json!({"tpslId": id.to_string(), "code": "0"}))
            .collect();
        h.respond(
            first,
            &serde_json::json!({"code":"0", "data":replies}).to_string(),
        );
        if veto {
            h.ws(&frame(110, 5));
        }
        resume_after(&mut h, 1000.0);
        for id in 200..210 {
            let request = h.take("order-tpsl");
            let placement: serde_json::Value =
                serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
            assert_eq!(placement["slTriggerPrice"], "55000");
            assert_eq!(placement["slTriggerPriceType"], "mark");
            assert!(placement.get("tpTriggerPrice").is_none());
            h.respond(
                request,
                &serde_json::json!({"code":"0", "data":{"tpslId":id.to_string(),"code":"0"}})
                    .to_string(),
            );
            resume_after(&mut h, 350.0);
        }
        if !veto {
            h.reply("cancel-tpsl", r#"{"code":"0","data":[]}"#);
        }
        assert_eq!(
            h.requests
                .iter()
                .filter(|(_, path)| path.contains("cancel-tpsl"))
                .count(),
            if veto { 1 } else { 2 }
        );
        assert!(
            !h.pending
                .iter()
                .any(|request| request.method == Method::Post)
        );
        let stop = h.e.store().order("110__stop_loss").unwrap();
        assert_eq!(stop.amount, if veto { 0.005 } else { 0.004 });
        if veto {
            assert!(
                h.failures
                    .last()
                    .unwrap()
                    .message
                    .contains("protection changed")
            );
        } else {
            assert_eq!(
                h.failures.last().unwrap().outcome,
                Some(safe_cex_engine::Outcome::Unknown)
            );
        }
    }
}

#[test]
fn adding_full_position_tp_checks_stop_at_cancel_release() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    let stop = r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"}]}"#;
    h.ws(stop);
    let orders = serde_json::from_str(r#"[{"symbol":"BTCUSDT","type":"take_profit_market","side":"sell","amount":0,"price":65000}]"#).unwrap();
    h.handle(
        1.0,
        Event::Command(Command::PlaceOrders { command: 7, orders }),
    );
    h.ws(&stop.replace("55000", "54900"));
    assert!(h.requests.iter().all(|(method, _)| *method == Method::Get));
    assert_eq!(h.e.store().order("91__stop_loss").unwrap().price, 54900.0);
    assert!(
        h.failures
            .last()
            .unwrap()
            .message
            .contains("protection changed")
    );
}

#[test]
fn guarded_replacement_requires_recoverable_position_and_matching_addition() {
    for (adding, geometry) in [
        (false, ""),
        (true, ""),
        (true, r#","marginMode":"isolated","positionSide":"long""#),
    ] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        let (size, tp) = if adding {
            ("-1", "")
        } else {
            ("4", r#","tpTriggerPrice":"65000""#)
        };
        h.ws(&format!(r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"{size}","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"{geometry}{tp}}}]}}"#));
        if adding {
            place_full_position_tp(&mut h);
        } else {
            seed_distinct_bracket(&mut h, 92, 54000, 5);
            cancel_distinct_take_profits(&mut h, &[91, 92]);
        }
        assert!(h.requests.iter().all(|(method, _)| *method == Method::Get));
        assert!(!h.failures.is_empty());
    }
}

fn place_full_position_tp(h: &mut Harness) {
    let orders = serde_json::from_str(r#"[{"symbol":"BTCUSDT","type":"take_profit_market","side":"sell","amount":0,"price":65000}]"#).unwrap();
    h.handle(
        1.0,
        Event::Command(Command::PlaceOrders { command: 7, orders }),
    );
    h.collect();
}

#[test]
fn a_native_size_that_reads_0_is_whole_position_protection() {
    // As on master, an omitted, malformed or null size reads 0: whole-position protection,
    // so its protective cancel goes out as any whole-position order's does.
    for adding in [false, true] {
        for size in ["", r#","size":"malformed""#, r#","size":null"#] {
            let mut h = Harness::new();
            h.open_private();
            h.seed();
            let tp = if adding {
                ""
            } else {
                r#","tpTriggerPrice":"65000""#
            };
            h.ws(&format!(r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","tpslId":"91","side":"sell","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"{size}{tp}}}]}}"#));
            if adding {
                place_full_position_tp(&mut h);
            } else {
                seed_distinct_bracket(&mut h, 92, 54000, 5);
                cancel_distinct_take_profits(&mut h, &[91, 92]);
            }
            let cancel = h.take("cancel-tpsl");
            let sent: serde_json::Value =
                serde_json::from_str(cancel.body.as_deref().unwrap()).unwrap();
            let mut ids: Vec<_> = sent
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["tpslId"].as_str().unwrap().to_owned())
                .collect();
            ids.sort();
            let expected: &[&str] = if adding { &["91"] } else { &["91", "92"] };
            assert_eq!(ids, expected, "{size}: {:?}", cancel.body);
        }
    }
}

#[test]
fn private_cancel_before_exact_ack_retains_owed_stop() {
    for (adding, explicit) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        if adding {
            h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"}]}"#);
            place_full_position_tp(&mut h);
        } else {
            seed_distinct_bracket(&mut h, 91, 55000, 4);
            seed_distinct_bracket(&mut h, 92, 54000, 5);
            cancel_distinct_take_profits(&mut h, &[91, 92]);
        }
        let cancel = h.take("cancel-tpsl");
        // A complete terminal row; the explicit one reports a stop moved in flight.
        let size = if adding {
            "-1"
        } else {
            r#"4","tpTriggerPrice":"65000"#
        };
        let stop = if explicit {
            r#""slTriggerPrice":"54900","slTriggerPriceType":"last""#
        } else {
            r#""slTriggerPrice":"55000","slTriggerPriceType":"mark""#
        };
        h.ws(&format!(r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"{size}","marginMode":"cross","positionSide":"net",{stop},"state":"canceled"}}]}}"#));
        let reply = if adding {
            r#"{"code":"0","data":[{"tpslId":"91","code":"0"}]}"#
        } else {
            r#"{"code":"0","data":[{"tpslId":"91","code":"0"},{"tpslId":"92","code":"0"}]}"#
        };
        h.respond(cancel, reply);
        resume_after(&mut h, 1000.0);
        let restore = h.take("order-tpsl");
        let payload: serde_json::Value =
            serde_json::from_str(restore.body.as_deref().unwrap()).unwrap();
        assert_eq!(
            payload["slTriggerPrice"],
            if explicit { "54900" } else { "55000" }
        );
        assert_eq!(
            payload["slTriggerPriceType"],
            if explicit { "last" } else { "mark" }
        );
        assert_eq!(payload["size"], if adding { "-1" } else { "4" });
    }
}

#[test]
fn owed_stop_that_fails_its_ack_recheck_is_not_restored() {
    for (field, value, reason) in [
        (
            "slTriggerPriceType",
            "unreadable",
            "trigger source needs to load",
        ),
        ("side", "buy", "no longer matches its native identity"),
    ] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        let mut row = serde_json::json!({"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"});
        let frame = |row: &serde_json::Value| {
            serde_json::json!({"arg":{"channel":"orders-algo"},"data":[row]}).to_string()
        };
        h.ws(&frame(&row));
        place_full_position_tp(&mut h);
        let cancel = h.take("cancel-tpsl");
        // The stop changes after the cancel left and before BloFin acknowledges it.
        row[field] = value.into();
        h.ws(&frame(&row));
        h.respond(
            cancel,
            r#"{"code":"0","data":[{"tpslId":"91","code":"0"}]}"#,
        );
        if h.actions.iter().any(
            |action| matches!(action, Action::SetTimer { at_ms, .. } if *at_ms == h.now + 1000.0),
        ) {
            resume_after(&mut h, 1000.0);
        }
        assert!(
            h.requests
                .iter()
                .all(|(_, path)| !path.ends_with("/order-tpsl")),
            "{field}: {:?}",
            h.requests
        );
        let error = h.failures.last().expect("the command ends");
        assert!(error.message.contains(reason), "{field}: {}", error.message);
    }
}

#[test]
fn uncertain_restore_answer_is_named_unconfirmed_and_never_resent() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"}]}"#);
    place_full_position_tp(&mut h);
    h.reply(
        "cancel-tpsl",
        r#"{"code":"0","data":[{"tpslId":"91","code":"0"}]}"#,
    );
    resume_after(&mut h, 1000.0);
    h.reply(
        "order-tpsl",
        r#"{"code":"","msg":"internal failure","data":null}"#,
    );
    for pause in [350.0, 1000.0] {
        if h.actions.iter().any(
            |action| matches!(action, Action::SetTimer { at_ms, .. } if *at_ms == h.now + pause),
        ) {
            resume_after(&mut h, pause);
        }
    }
    assert_eq!(
        h.requests
            .iter()
            .filter(|(_, path)| path.ends_with("/order-tpsl"))
            .count(),
        1
    );
    let error = h.failures.last().expect("the command ends");
    assert!(
        error.message.contains("BTC-USDT 91 (unconfirmed)"),
        "{}",
        error.message
    );
    // The named stops are detail; the one action sentence stays last.
    assert!(
        !error.message.contains("..")
            && error.message.rfind("BTC-USDT 91") < error.message.rfind("Check"),
        "{}",
        error.message
    );
    assert_eq!(
        error.protection,
        Some(safe_cex_engine::error::Protection::Unprotected)
    );
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
}

#[test]
fn restore_ack_with_cross_market_id_needs_market_or_caller_evidence() {
    for (identified, listed, retained) in [
        (false, true, false),
        (true, true, false),
        (false, false, false),
        (true, false, false),
        (false, true, true),
        (true, true, true),
    ] {
        let mut instruments: serde_json::Value = serde_json::from_str(INSTRUMENT).unwrap();
        let mut eth = instruments["data"][0].clone();
        eth["instId"] = "ETH-USDT".into();
        eth["baseCurrency"] = "ETH".into();
        instruments["data"].as_array_mut().unwrap().push(eth);
        let mut h = Harness::with_instruments(&instruments.to_string());
        h.open_private();
        h.seed();
        if listed {
            h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"ETH-USDT","tpslId":"191","side":"sell","size":"4","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"}]}"#);
            if retained {
                h.e.store_mut().set_orders(vec![]);
                assert!(h.e.store().lost_order("191__stop_loss").is_some());
            }
        } else {
            place(
                &mut h,
                r#"[{"symbol":"ETHUSDT","type":"stop_market","side":"sell","amount":0,"price":55000}]"#,
            );
            h.reply(
                "order-tpsl",
                r#"{"code":"0","data":{"tpslId":"191","code":"0"}}"#,
            );
        }
        h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"}]}"#);
        place_full_position_tp(&mut h);
        h.reply(
            "cancel-tpsl",
            r#"{"code":"0","data":[{"tpslId":"91","code":"0"}]}"#,
        );
        resume_after(&mut h, 1000.0);
        let mut ack = serde_json::json!({"code":"0","data":{"tpslId":"191","code":"0"}});
        if identified {
            ack["data"]["instId"] = "BTC-USDT".into();
        }
        h.reply("order-tpsl", &ack.to_string());
        if identified {
            assert!(h.failures.is_empty());
        } else {
            assert_eq!(
                h.failures.last().unwrap().outcome,
                Some(safe_cex_engine::Outcome::Unknown)
            );
        }
        if identified {
            let writes = h
                .requests
                .iter()
                .filter(|(method, _)| *method == Method::Post)
                .count();
            h.handle(
                h.now,
                Event::Command(Command::CancelOrders {
                    command: 9,
                    ids: vec!["191".into()],
                }),
            );
            h.collect();
            assert_eq!(
                h.requests
                    .iter()
                    .filter(|(method, _)| *method == Method::Post)
                    .count(),
                writes
            );
            assert!(h.failures.last().unwrap().message.contains("ambiguous"));
        }
        if listed {
            let store = h.e.store();
            let order = if retained {
                store.lost_order("191__stop_loss")
            } else {
                store.order("191__stop_loss")
            };
            assert_eq!(order.unwrap().symbol, "ETHUSDT");
        } else {
            let instruments: &[&str] = if identified {
                &["ETH", "BTC"]
            } else {
                &["ETH"]
            };
            for market in instruments {
                h.handle(
                    h.now,
                    Event::Command(Command::CancelSymbolOrders {
                        command: 8,
                        symbol: format!("{market}USDT"),
                    }),
                );
                h.collect();
                let cancel = h.take("cancel-tpsl");
                let payload: serde_json::Value =
                    serde_json::from_str(cancel.body.as_deref().unwrap()).unwrap();
                assert_eq!(payload[0]["instId"], format!("{market}-USDT"));
                h.respond(
                    cancel,
                    r#"{"code":"0","data":[{"tpslId":"191","code":"0"}]}"#,
                );
            }
        }
    }
}

#[test]
fn ordinary_projection_cannot_hide_an_acknowledged_protective_route() {
    for (ordinary_market, retained) in [("BTC", false), ("ETH", false), ("ETH", true)] {
        let mut instruments: serde_json::Value = serde_json::from_str(INSTRUMENT).unwrap();
        let mut eth = instruments["data"][0].clone();
        eth["instId"] = "ETH-USDT".into();
        eth["baseCurrency"] = "ETH".into();
        instruments["data"].as_array_mut().unwrap().push(eth);
        let mut h = Harness::with_instruments(&instruments.to_string());
        h.open_private();
        h.seed();
        h.ws(&format!(r#"{{"arg":{{"channel":"orders"}},"data":[{{"instId":"{ordinary_market}-USDT","orderId":"191","orderCategory":"normal","side":"buy","size":"2","price":"60000","state":"live"}}]}}"#));
        if retained {
            h.e.store_mut().set_orders(vec![]);
            assert!(h.e.store().lost_order("191").is_some());
        }
        place(
            &mut h,
            r#"[{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":55000}]"#,
        );
        h.reply(
            "order-tpsl",
            r#"{"code":"0","data":{"tpslId":"191","code":"0"}}"#,
        );
        h.handle(
            h.now,
            Event::Command(Command::CancelOrders {
                command: 8,
                ids: vec!["191".into()],
            }),
        );
        h.collect();
        assert!(h.failures.last().unwrap().message.contains("ambiguous"));
        if ordinary_market == "BTC" {
            h.e.store_mut()
                .set_order_status("191", safe_cex_engine::model::OrderStatus::Canceled);
        }
        {
            h.handle(
                h.now,
                Event::Command(Command::CancelSymbolOrders {
                    command: 9,
                    symbol: "BTCUSDT".into(),
                }),
            );
            h.collect();
            let cancel = h.take("cancel-tpsl");
            let payload: serde_json::Value =
                serde_json::from_str(cancel.body.as_deref().unwrap()).unwrap();
            assert_eq!(payload[0]["instId"], "BTC-USDT");
            assert_eq!(payload[0]["tpslId"], "191");
        }
    }
}

#[test]
fn owned_terminal_evidence_does_not_hide_the_same_native_id_on_another_market() {
    for (ack, rest) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut instruments: serde_json::Value = serde_json::from_str(INSTRUMENT).unwrap();
        let mut eth = instruments["data"][0].clone();
        eth["instId"] = "ETH-USDT".into();
        eth["baseCurrency"] = "ETH".into();
        instruments["data"].as_array_mut().unwrap().push(eth);
        let mut h = Harness::with_instruments(&instruments.to_string());
        h.open_private();
        h.seed();
        let btc = r#"{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"4","slTriggerPrice":"55000","state":"live"}"#;
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{btc}]}}"#
        ));
        if ack {
            h.handle(
                h.now,
                Event::Command(Command::CancelOrders {
                    command: 8,
                    ids: vec!["91__stop_loss".into()],
                }),
            );
            h.collect();
            h.reply(
                "cancel-tpsl",
                r#"{"code":"0","data":[{"tpslId":"91","code":"0"}]}"#,
            );
        } else {
            h.ws(&format!(
                r#"{{"arg":{{"channel":"orders-algo"}},"data":[{}]}}"#,
                btc.replace("live", "canceled")
            ));
        }
        if rest {
            h.e.store_mut().remove_orders(&["91__stop_loss"]);
        }
        let eth = btc.replace("BTC-USDT", "ETH-USDT");
        if rest {
            h.handle(10_000.0, Event::TimerFired { timer: h.tick });
            h.collect();
            h.reply("account/positions", r#"{"code":"0","data":[]}"#);
            h.reply("balances", r#"{"code":"0","data":[]}"#);
            h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
            h.reply(
                "orders-tpsl-pending",
                &format!(r#"{{"code":"0","data":[{eth}]}}"#),
            );
            h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
            h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
        } else {
            h.ws(&format!(
                r#"{{"arg":{{"channel":"orders-algo"}},"data":[{eth}]}}"#
            ));
        }
        let order = h.e.store().order("91__stop_loss").unwrap();
        assert_eq!(order.symbol, "ETHUSDT");
        assert_eq!(order.status, safe_cex_engine::model::OrderStatus::Open);
    }
}

#[test]
fn unowned_foreign_terminal_does_not_hide_a_new_native_projection() {
    for rest in [false, true] {
        let mut instruments: serde_json::Value = serde_json::from_str(INSTRUMENT).unwrap();
        let mut eth = instruments["data"][0].clone();
        eth["instId"] = "ETH-USDT".into();
        eth["baseCurrency"] = "ETH".into();
        instruments["data"].as_array_mut().unwrap().push(eth);
        let mut h = Harness::with_instruments(&instruments.to_string());
        h.open_private();
        let foreign = r#"{"instId":"ETH-USDT","tpslId":"91","side":"sell","size":"4","slTriggerPrice":"55000","state":"effective"}"#;
        let btc = foreign
            .replace("ETH-USDT", "BTC-USDT")
            .replace("effective", "live");
        if rest {
            h.modes();
            h.reply(
                "account/positions",
                &format!(r#"{{"code":"0","data":[{POSITION}]}}"#),
            );
            h.reply("balances", r#"{"code":"0","data":[]}"#);
            h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
            h.reply(
                "orders-tpsl-pending",
                &format!(r#"{{"code":"0","data":[{foreign},{btc}]}}"#),
            );
            h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
            h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
        } else {
            h.seed();
            h.ws(&format!(
                r#"{{"arg":{{"channel":"orders-algo"}},"data":[{foreign},{btc}]}}"#
            ));
        }
        let stop = h.e.store().order("91__stop_loss").unwrap();
        assert_eq!(stop.symbol, "BTCUSDT");
        assert_eq!(stop.status, safe_cex_engine::model::OrderStatus::Open);
    }
}

#[test]
fn first_seen_complete_terminal_stop_hides_a_delayed_live_frame() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    let effective = r#"{"instId":"BTC-USDT","tpslId":"91","clientOrderId":"callerA","side":"sell","size":"4","slTriggerPrice":"55000","state":"effective"}"#;
    let live = effective.replace("effective", "live");
    h.ws(&format!(
        r#"{{"arg":{{"channel":"orders-algo"}},"data":[{effective}]}}"#
    ));
    h.ws(&format!(
        r#"{{"arg":{{"channel":"orders-algo"}},"data":[{live}]}}"#
    ));
    assert!(
        h.e.store()
            .order("91__stop_loss")
            .is_none_or(|stop| stop.status != safe_cex_engine::model::OrderStatus::Open)
    );
}

#[test]
fn conditional_can_reuse_a_terminal_ordinary_display_id() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    seed_order(&mut h, "91", "");
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"91","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","price":"60000","state":"canceled"}]}"#);
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","algoId":"91","orderType":"trigger","side":"buy","size":"4","triggerPrice":"55000","state":"live"}]}"#);
    let order = h.e.store().order("91").unwrap();
    assert_eq!(order.kind, safe_cex_engine::model::OrderType::Conditional);
    assert_eq!(order.status, safe_cex_engine::model::OrderStatus::Open);
}

#[test]
fn whole_native_cancel_takes_precedence_over_a_projected_leg() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    seed_distinct_bracket(&mut h, 91, 55000, 4);
    h.handle(
        h.now,
        Event::Command(Command::CancelOrders {
            command: 8,
            ids: vec!["91".into(), "91__take_profit".into()],
        }),
    );
    h.collect();
    h.reply(
        "cancel-tpsl",
        r#"{"code":"0","data":[{"tpslId":"91","code":"0"}]}"#,
    );
    // A replacement queued by the ACK would leave after the native cancel's pause.
    if h.actions
        .iter()
        .any(|action| matches!(action, Action::SetTimer { at_ms, .. } if *at_ms == h.now + 1000.0))
    {
        resume_after(&mut h, 1000.0);
    }
    assert!(
        h.requests
            .iter()
            .all(|(_, path)| !path.ends_with("/order-tpsl"))
    );
    assert!(h.actions.iter().any(|a| matches!(
        a,
        Action::Notice(Notice::CommandDone { command: 8, .. })
            | Action::Notice(Notice::CommandFailed { command: 8, .. })
    )));
    assert_eq!(
        h.e.store().order("91__stop_loss").unwrap().status,
        safe_cex_engine::model::OrderStatus::Canceled
    );
}

#[test]
fn contradictory_placement_envelope_creates_no_cancel_route() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    place(
        &mut h,
        r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":54000}]"#,
    );
    h.reply(
        "batch-orders",
        r#"{"code":"1","data":[{"orderId":"191","code":"0"}]}"#,
    );
    h.handle(
        h.now,
        Event::Command(Command::CancelOrders {
            command: 8,
            ids: vec!["191".into()],
        }),
    );
    h.collect();
    assert!(
        h.pending
            .iter()
            .all(|request| !request.url.ends_with("/cancel-batch-orders"))
    );
}

#[test]
fn foreign_terminal_fill_prefix_does_not_hide_a_new_order_in_either_feed() {
    for rest in [false, true] {
        let mut instruments: serde_json::Value = serde_json::from_str(INSTRUMENT).unwrap();
        let mut eth = instruments["data"][0].clone();
        eth["instId"] = "ETH-USDT".into();
        eth["baseCurrency"] = "ETH".into();
        instruments["data"].as_array_mut().unwrap().push(eth);
        let mut h = Harness::with_instruments(&instruments.to_string());
        h.open_private();
        h.seed();
        seed_order(&mut h, "91", "");
        h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"91","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","price":"60000","filledSize":"4","averagePrice":"60000","state":"filled"}]}"#);
        assert_eq!(
            h.e.store().order("91").unwrap().status,
            safe_cex_engine::model::OrderStatus::Closed
        );
        if !rest {
            h.e.store_mut().remove_orders(&["91"]);
        }
        let eth = r#"{"instId":"ETH-USDT","orderId":"91","orderCategory":"normal","orderType":"limit","side":"buy","size":"4","price":"60000","state":"live"}"#;
        if rest {
            h.handle(10_000.0, Event::TimerFired { timer: h.tick });
            h.collect();
            h.reply("account/positions", r#"{"code":"0","data":[]}"#);
            h.reply("balances", r#"{"code":"0","data":[]}"#);
            h.reply(
                "orders-pending",
                &format!(r#"{{"code":"0","data":[{eth}]}}"#),
            );
            h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
            h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
            h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
        } else {
            h.ws(&format!(
                r#"{{"arg":{{"channel":"orders"}},"data":[{eth}]}}"#
            ));
        }
        assert_eq!(h.e.store().order("91").unwrap().symbol, "ETHUSDT");
    }
}

#[test]
fn raw_cancel_prefers_live_stop_and_accepts_both_legs_retained() {
    for live_stop in [true, false] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        seed_distinct_bracket(&mut h, 91, 55000, 4);
        let live = h.e.store().order("91__stop_loss").unwrap().clone();
        h.e.store_mut()
            .set_orders(if live_stop { vec![live] } else { vec![] });
        assert!(h.e.store().lost_order("91__take_profit").is_some());
        h.handle(
            h.now,
            Event::Command(Command::CancelOrders {
                command: 8,
                ids: vec!["91".into()],
            }),
        );
        h.collect();
        let cancel = h.take("cancel-tpsl");
        let body: serde_json::Value =
            serde_json::from_str(cancel.body.as_deref().unwrap()).unwrap();
        assert_eq!(body[0]["tpslId"], "91");
    }
}

#[test]
fn late_projection_of_second_placement_keeps_its_own_caller_identity() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    place(
        &mut h,
        r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":54000},{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":53000}]"#,
    );
    let placement = h.take("batch-orders");
    let payload: serde_json::Value =
        serde_json::from_str(placement.body.as_deref().unwrap()).unwrap();
    let client = payload[1]["clientOrderId"].as_str().unwrap();
    h.respond(
        placement,
        r#"{"code":"0","data":[{"orderId":"191","code":"0"},{"orderId":"192","code":"0"}]}"#,
    );
    h.handle(
        h.now,
        Event::Command(Command::CancelOrders {
            command: 8,
            ids: vec!["192".into()],
        }),
    );
    h.collect();
    let cancel = h.take("cancel-batch-orders");
    seed_order(&mut h, "192", &format!(r#","clientOrderId":"{client}""#));
    h.respond(
        cancel,
        r#"{"code":"0","data":[{"orderId":"192","code":"0"}]}"#,
    );
    assert_eq!(
        h.e.store().order("192").unwrap().status,
        safe_cex_engine::model::OrderStatus::Canceled
    );
}

#[test]
fn conflicting_cancel_caller_or_replaced_survivor_cannot_release_restore() {
    for changed_survivor in [false, true] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        seed_distinct_bracket(&mut h, 91, 55000, 4);
        seed_distinct_bracket(&mut h, 92, 54000, 5);
        cancel_distinct_take_profits(&mut h, &[91, 92]);
        let cancel = h.take("cancel-tpsl");
        if changed_survivor {
            h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","clientOrderId":"replacement","side":"sell","size":"4","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"}]}"#);
        }
        let mut row = serde_json::json!({"tpslId":"91","code":"0"});
        if !changed_survivor {
            row["clientOrderId"] = "unrelated".into();
        }
        h.respond(
            cancel,
            &serde_json::json!({"code":"0","data":[row, {"tpslId":"92","code":"102014"}]})
                .to_string(),
        );
        if h.actions.iter().any(
            |action| matches!(action, Action::SetTimer { at_ms, .. } if *at_ms == h.now + 1000.0),
        ) {
            resume_after(&mut h, 1000.0);
        }
        assert_eq!(
            h.requests
                .iter()
                .filter(|(_, path)| path.ends_with("/order-tpsl"))
                .count(),
            0
        );
        assert_eq!(
            h.e.store().order("91__stop_loss").unwrap().status,
            safe_cex_engine::model::OrderStatus::Open
        );
        if changed_survivor {
            let failure = h.failures.last().unwrap();
            assert_eq!(
                failure.protection,
                Some(safe_cex_engine::error::Protection::Unprotected)
            );
            assert!(failure.message.contains("BTC-USDT 91 (not sent)"));
        }
    }
}

#[test]
fn replacement_protection_neither_inherits_old_reference_nor_loses_its_leg_to_old_caller() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    let bracket = r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"4","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","slTriggerPrice":"55000","slTriggerPriceType":"mark","clientOrderId":"callerA","state":"live"}]}"#;
    h.ws(bracket);
    h.ws(&bracket
        .replace(r#""slTriggerPriceType":"mark","#, "")
        .replace("callerA", "callerB"));
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","clientOrderId":"callerA","tpTriggerPrice":null,"state":"live"}]}"#);
    let stop = h.e.store().order("91__stop_loss").unwrap();
    assert_eq!(stop.client_order_id.as_deref(), Some("callerB"));
    assert_eq!(stop.extra.as_ref().unwrap().sl_trigger_type, None);
    assert_eq!(
        h.e.store()
            .order("91__take_profit")
            .unwrap()
            .client_order_id
            .as_deref(),
        Some("callerB")
    );
}

#[test]
fn listed_cancel_preserves_new_caller_from_an_untagged_old_terminal_frame() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    seed_order(&mut h, "191", r#","clientOrderId":"callerA""#);
    h.handle(
        h.now,
        Event::Command(Command::CancelOrders {
            command: 8,
            ids: vec!["191".into()],
        }),
    );
    h.collect();
    h.reply(
        "cancel-batch-orders",
        r#"{"code":"0","data":[{"orderId":"191","code":"0"}]}"#,
    );
    seed_order(&mut h, "191", r#","clientOrderId":"callerB""#);
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"191","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","price":"60000","state":"canceled"}]}"#);
    let order = h.e.store().order("191").unwrap();
    assert_eq!(order.client_order_id.as_deref(), Some("callerB"));
    assert_eq!(order.status, safe_cex_engine::model::OrderStatus::Open);
}

/// CodeRabbit 4972704670: an accepted ACK that cannot settle the newly attributed order
/// keeps it open and asks for a census at once.
#[test]
fn an_accepted_ack_without_the_new_caller_reconciles_at_once() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    seed_order(&mut h, "191", "");
    h.handle(
        h.now,
        Event::Command(Command::CancelOrders {
            command: 8,
            ids: vec!["191".into()],
        }),
    );
    h.collect();
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"191","clientOrderId":"callerA","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","price":"60000","state":"live"}]}"#);
    h.reply(
        "cancel-batch-orders",
        r#"{"code":"0","data":[{"orderId":"191","code":"0"}]}"#,
    );
    let order = h.e.store().order("191").unwrap();
    assert_eq!(order.status, safe_cex_engine::model::OrderStatus::Open);
    assert!(
        h.pending.iter().any(|r| r.url.contains("orders-pending")),
        "{:?}",
        h.pending.iter().map(|r| &r.url).collect::<Vec<_>>()
    );
}

#[test]
fn cancel_ack_confirms_the_first_caller_but_not_another() {
    for (ack, ends) in [("callerA", true), ("callerB", false)] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        seed_order(&mut h, "191", "");
        h.handle(
            h.now,
            Event::Command(Command::CancelOrders {
                command: 8,
                ids: vec!["191".into()],
            }),
        );
        h.collect();
        h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"191","clientOrderId":"callerA","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","price":"60000","state":"live"}]}"#);
        h.reply(
            "cancel-batch-orders",
            &format!(
                r#"{{"code":"0","data":[{{"orderId":"191","clientOrderId":"{ack}","code":"0"}}]}}"#
            ),
        );
        let order = h.e.store().order("191").unwrap();
        assert_eq!(order.client_order_id.as_deref(), Some("callerA"));
        assert_eq!(
            order.status == safe_cex_engine::model::OrderStatus::Open,
            !ends,
            "ack {ack}: {:?}",
            order.status
        );
    }
}

#[test]
fn ordinary_cancel_rechecks_caller_at_http_release() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    seed_order(&mut h, "191", r#","clientOrderId":"callerA""#);
    h.handle(
        h.now,
        Event::Command(Command::CancelOrders {
            command: 8,
            ids: vec!["191".into()],
        }),
    );
    h.e.store_mut().update_order("191", |order| {
        order.client_order_id = Some("callerB".into())
    });
    h.collect();
    assert!(
        h.pending
            .iter()
            .all(|request| !request.url.ends_with("/cancel-batch-orders"))
    );
    assert!(
        h.failures
            .last()
            .unwrap()
            .message
            .contains("cancel target changed before release")
    );
}

#[test]
fn symbol_cancel_keeps_both_native_families_for_the_same_id() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    seed_order(&mut h, "191", "");
    place(
        &mut h,
        r#"[{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":55000}]"#,
    );
    h.reply(
        "order-tpsl",
        r#"{"code":"0","data":{"tpslId":"191","code":"0"}}"#,
    );
    h.handle(
        h.now,
        Event::Command(Command::CancelSymbolOrders {
            command: 8,
            symbol: "BTCUSDT".into(),
        }),
    );
    h.collect();
    h.reply(
        "cancel-batch-orders",
        r#"{"code":"0","data":[{"orderId":"191","code":"0"}]}"#,
    );
    resume_after(&mut h, 350.0);
    let stop_cancel = h.take("cancel-tpsl");
    assert!(
        stop_cancel
            .body
            .as_deref()
            .unwrap()
            .contains(r#""tpslId":"191""#)
    );
}

#[test]
fn anonymous_cancel_success_does_not_bind_the_requested_order() {
    for instrument in ["BTC-USDT", "ETH-USDT"] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        seed_order(&mut h, "191", "");
        h.handle(
            h.now,
            Event::Command(Command::CancelOrders {
                command: 8,
                ids: vec!["191".into()],
            }),
        );
        h.collect();
        h.reply(
            "cancel-batch-orders",
            &serde_json::json!({"code":"0","data":[{"instId":instrument,"code":"0"}]}).to_string(),
        );
        assert_eq!(
            h.failures.last().unwrap().outcome,
            Some(safe_cex_engine::Outcome::Unknown)
        );
        assert_eq!(
            h.e.store().order("191").unwrap().status,
            safe_cex_engine::model::OrderStatus::Open
        );
    }
}

#[test]
fn duplicate_or_contradictory_cancel_ack_does_not_consume_ack_only_route() {
    for ack in [
        r#"{"code":"0","data":[{"orderId":"191","code":"0"},{"orderId":"191","code":"102014"}]}"#,
        r#"{"code":"102014","data":[{"orderId":"191","code":"0"}]}"#,
    ] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        place(
            &mut h,
            r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":54000}]"#,
        );
        h.reply(
            "batch-orders",
            r#"{"code":"0","data":[{"orderId":"191","code":"0"}]}"#,
        );
        let ask = |h: &mut Harness| {
            h.handle(
                h.now,
                Event::Command(Command::CancelOrders {
                    command: 8,
                    ids: vec!["191".into()],
                }),
            );
            h.collect();
        };
        ask(&mut h);
        h.reply("cancel-batch-orders", ack);
        assert_eq!(
            h.failures.last().unwrap().outcome,
            Some(safe_cex_engine::Outcome::Unknown)
        );
        ask(&mut h);
        let retry = h.take("cancel-batch-orders");
        assert!(retry.body.as_deref().unwrap().contains("191"));
        seed_order(&mut h, "191", "");
        assert_eq!(
            h.e.store().order("191").unwrap().status,
            safe_cex_engine::model::OrderStatus::Open
        );
    }
}

#[test]
fn explicit_caller_generations_keep_terminal_and_fill_evidence_separate() {
    for rest in [false, true] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        seed_order(&mut h, "191", r#","clientOrderId":"callerA""#);
        let terminal = r#"{"instId":"BTC-USDT","orderId":"191","orderCategory":"normal","orderType":"limit","side":"buy","size":"10","price":"60000","filledSize":"4","averagePrice":"60000","state":"filled","clientOrderId":"callerA"}"#;
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders"}},"data":[{terminal}]}}"#
        ));
        let open = terminal
            .replace("callerA", "callerB")
            .replace(r#""filledSize":"4""#, r#""filledSize":"0""#)
            .replace(r#""state":"filled""#, r#""state":"live""#);
        if rest {
            h.handle(10_000.0, Event::TimerFired { timer: h.tick });
            h.collect();
            h.reply("account/positions", r#"{"code":"0","data":[]}"#);
            h.reply("balances", r#"{"code":"0","data":[]}"#);
            h.reply(
                "orders-pending",
                &format!(r#"{{"code":"0","data":[{open}]}}"#),
            );
            h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
            h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
            h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
        } else {
            h.ws(&format!(
                r#"{{"arg":{{"channel":"orders"}},"data":[{open}]}}"#
            ));
        }
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders"}},"data":[{terminal}]}}"#
        ));
        let delayed = terminal.replace(r#""state":"filled""#, r#""state":"partially_filled""#);
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders"}},"data":[{delayed}]}}"#
        ));
        let order = h.e.store().order("191").unwrap();
        assert_eq!(order.client_order_id.as_deref(), Some("callerB"));
        assert_eq!(order.filled, 0.0);
        assert_eq!(order.status, safe_cex_engine::model::OrderStatus::Open);
    }
}

#[test]
fn exact_ack_only_cancel_fences_late_original_with_foreign_occupant() {
    for rest in [false, true] {
        let mut instruments: serde_json::Value = serde_json::from_str(INSTRUMENT).unwrap();
        let mut eth = instruments["data"][0].clone();
        eth["instId"] = "ETH-USDT".into();
        eth["baseCurrency"] = "ETH".into();
        instruments["data"].as_array_mut().unwrap().push(eth);
        let mut h = Harness::with_instruments(&instruments.to_string());
        h.open_private();
        h.seed();
        place(
            &mut h,
            r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":54000}]"#,
        );
        let placement = h.take("batch-orders");
        let payload: serde_json::Value =
            serde_json::from_str(placement.body.as_deref().unwrap()).unwrap();
        let client = payload[0]["clientOrderId"].as_str().unwrap();
        h.respond(
            placement,
            r#"{"code":"0","data":[{"orderId":"191","code":"0"}]}"#,
        );
        h.handle(
            h.now,
            Event::Command(Command::CancelOrders {
                command: 8,
                ids: vec!["191".into()],
            }),
        );
        h.collect();
        let cancel = h.take("cancel-batch-orders");
        let foreign = r#"{"instId":"ETH-USDT","orderId":"191","orderCategory":"normal","side":"buy","size":"2","price":"60000","state":"live"}"#;
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders"}},"data":[{foreign}]}}"#
        ));
        h.respond(
            cancel,
            r#"{"code":"0","data":[{"orderId":"191","instId":"BTC-USDT","code":"0"}]}"#,
        );
        let current = h.e.store().order("191").unwrap();
        assert_eq!(current.symbol, "ETHUSDT");
        assert_eq!(current.status, safe_cex_engine::model::OrderStatus::Open);
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders"}},"data":[{}]}}"#,
            foreign.replace("live", "canceled")
        ));
        h.e.store_mut().remove_orders(&["191"]);
        let original = foreign.replace("ETH-USDT", "BTC-USDT").replace(
            r#""state":"live""#,
            &format!(r#""state":"live","clientOrderId":"{client}""#),
        );
        if rest {
            h.handle(10_000.0, Event::TimerFired { timer: h.tick });
            h.collect();
            h.reply("account/positions", r#"{"code":"0","data":[]}"#);
            h.reply("balances", r#"{"code":"0","data":[]}"#);
            h.reply(
                "orders-pending",
                &format!(r#"{{"code":"0","data":[{original}]}}"#),
            );
            h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
            h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
            h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
        } else {
            h.ws(&format!(
                r#"{{"arg":{{"channel":"orders"}},"data":[{original}]}}"#
            ));
        }
        assert!(h.e.store().order("191").is_none());
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders"}},"data":[{}]}}"#,
            original.replace(client, "replacement")
        ));
        assert_eq!(
            h.e.store().order("191").unwrap().client_order_id.as_deref(),
            Some("replacement")
        );
    }
}

#[test]
fn delayed_cancel_ack_settles_late_original_but_preserves_replacement_client() {
    for late_original in [true, false] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        let stop = r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"4","slTriggerPrice":"55000","state":"live"}]}"#;
        let client = if late_original {
            place(
                &mut h,
                r#"[{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":55000}]"#,
            );
            let placement = h.take("order-tpsl");
            let payload: serde_json::Value =
                serde_json::from_str(placement.body.as_deref().unwrap()).unwrap();
            h.respond(
                placement,
                r#"{"code":"0","data":{"tpslId":"91","code":"0"}}"#,
            );
            payload["clientOrderId"].as_str().unwrap().to_owned()
        } else {
            h.ws(stop);
            "replacement".into()
        };
        let id = if late_original { "91" } else { "91__stop_loss" };
        h.handle(
            h.now,
            Event::Command(Command::CancelOrders {
                command: 8,
                ids: vec![id.into()],
            }),
        );
        h.collect();
        let cancel = h.take("cancel-tpsl");
        h.ws(&stop.replace(
            r#""state":"live""#,
            &format!(r#""state":"live","clientOrderId":"{client}""#),
        ));
        h.respond(
            cancel,
            r#"{"code":"0","data":[{"tpslId":"91","code":"0"}]}"#,
        );
        let order = h.e.store().order("91__stop_loss").unwrap();
        assert_eq!(order.client_order_id.as_deref(), Some(client.as_str()));
        assert_eq!(
            order.status,
            if late_original {
                safe_cex_engine::model::OrderStatus::Canceled
            } else {
                safe_cex_engine::model::OrderStatus::Open
            }
        );
    }
}

#[test]
fn delayed_cancel_ack_cannot_cancel_a_reoccupied_projection() {
    let mut instruments: serde_json::Value = serde_json::from_str(INSTRUMENT).unwrap();
    let mut eth = instruments["data"][0].clone();
    eth["instId"] = "ETH-USDT".into();
    eth["baseCurrency"] = "ETH".into();
    instruments["data"].as_array_mut().unwrap().push(eth);
    let mut h = Harness::with_instruments(&instruments.to_string());
    h.open_private();
    h.seed();
    let btc = r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"4","slTriggerPrice":"55000","state":"live"}]}"#;
    h.ws(btc);
    h.handle(
        h.now,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["91__stop_loss".into()],
        }),
    );
    h.collect();
    let cancel = h.take("cancel-tpsl");
    // A census that no longer lists the BTC stop clears it, as on master.
    h.handle(10_000.0, Event::TimerFired { timer: h.tick });
    h.collect();
    for path in [
        "account/positions",
        "balances",
        "orders-pending",
        "orders-tpsl-pending",
        "orders-algo-pending",
    ] {
        if h.pending.iter().any(|request| request.url.contains(path)) {
            h.reply(path, r#"{"code":"0","data":[]}"#);
        }
    }
    assert!(h.e.store().order("91__stop_loss").is_none());
    h.ws(&btc.replace("BTC-USDT", "ETH-USDT"));
    assert_eq!(
        h.e.store().order("91__stop_loss").unwrap().symbol,
        "ETHUSDT"
    );
    h.respond(
        cancel,
        r#"{"code":"0","data":[{"tpslId":"91","code":"0"}]}"#,
    );
    let stop = h.e.store().order("91__stop_loss").unwrap();
    assert_eq!(stop.symbol, "ETHUSDT");
    assert_eq!(stop.status, safe_cex_engine::model::OrderStatus::Open);
    h.e.store_mut().remove_orders(&["91__stop_loss"]);
    h.ws(btc);
    assert!(h.e.store().order("91__stop_loss").is_none());
}

#[test]
fn native_fill_states_after_cancel_ack_fence_owed_restore() {
    for state in ["effective", "filled"] {
        for (adding, same_market) in [(true, true), (false, true), (true, false), (false, false)] {
            let mut instruments: serde_json::Value = serde_json::from_str(INSTRUMENT).unwrap();
            let mut eth = instruments["data"][0].clone();
            eth["instId"] = "ETH-USDT".into();
            eth["baseCurrency"] = "ETH".into();
            instruments["data"].as_array_mut().unwrap().push(eth);
            let mut h = Harness::with_instruments(&instruments.to_string());
            h.open_private();
            h.seed();
            if adding {
                h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"}]}"#);
                place_full_position_tp(&mut h);
                h.reply(
                    "cancel-tpsl",
                    r#"{"code":"0","data":[{"tpslId":"91","code":"0"}]}"#,
                );
            } else {
                seed_distinct_bracket(&mut h, 91, 55000, 4);
                seed_distinct_bracket(&mut h, 92, 54000, 5);
                cancel_distinct_take_profits(&mut h, &[91, 92]);
                h.reply(
                "cancel-tpsl",
                r#"{"code":"0","data":[{"tpslId":"91","code":"0"},{"tpslId":"92","code":"0"}]}"#,
            );
            }
            let market = if same_market { "BTC-USDT" } else { "ETH-USDT" };
            let id = if adding { 91 } else { 92 };
            if adding && same_market {
                h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"ETH-USDT","tpslId":"91","side":"sell","size":"4","tpTriggerPrice":"65000","state":"live"}]}"#);
                assert_eq!(
                    h.e.store().order("91__take_profit").unwrap().symbol,
                    "ETHUSDT"
                );
            }
            let geometry = if same_market {
                ""
            } else {
                r#","side":"sell","size":"4","slTriggerPrice":"54000""#
            };
            h.ws(&format!(r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"{market}","tpslId":"{id}","state":"{state}"{geometry}}}]}}"#));
            resume_after(&mut h, 1000.0);
            if !adding {
                let restore = h.take("order-tpsl");
                if same_market {
                    let sent: serde_json::Value =
                        serde_json::from_str(restore.body.as_deref().unwrap()).unwrap();
                    assert_eq!(sent["instId"], "BTC-USDT", "{sent}");
                    assert_eq!(sent["slTriggerPrice"], "55000", "{sent}");
                    assert_eq!(sent["size"], "4", "{sent}");
                }
                h.respond(
                    restore,
                    r#"{"code":"0","data":{"tpslId":"191","code":"0"}}"#,
                );
                resume_after(&mut h, 350.0);
            }
            assert_eq!(
                h.pending
                    .iter()
                    .any(|request| request.url.ends_with("/order-tpsl")),
                !same_market
            );
            if same_market {
                assert!(
                    h.failures
                        .last()
                        .unwrap()
                        .message
                        .contains("execution progress")
                );
            }
        }
    }
}

#[test]
fn contradictory_cancel_envelope_does_not_release_restoration() {
    for prior_confirmed_chunk in [false, true] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        let start = if prior_confirmed_chunk { 81 } else { 91 };
        for id in start..93 {
            seed_distinct_bracket(&mut h, id, 55000 - (id - start) * 100, id - start + 4);
        }
        cancel_distinct_take_profits(&mut h, &(start..93).collect::<Vec<_>>());
        if prior_confirmed_chunk {
            let confirmations: Vec<_> = (81..91)
                .map(|id| serde_json::json!({"tpslId":id.to_string(),"code":"0"}))
                .collect();
            h.reply(
                "cancel-tpsl",
                &serde_json::json!({"code":"0","data":confirmations}).to_string(),
            );
            resume_after(&mut h, 1000.0);
            for id in 81..91 {
                h.reply("order-tpsl", &serde_json::json!({"code":"0","data":{"tpslId":(100+id).to_string(),"code":"0"}}).to_string());
                resume_after(&mut h, 350.0);
            }
        }
        h.reply(
            "cancel-tpsl",
            r#"{"code":"102014","data":[{"tpslId":"91","code":"0"},{"tpslId":"92","code":"0"}]}"#,
        );
        assert_eq!(
            h.requests
                .iter()
                .filter(|(_, path)| path.ends_with("/order-tpsl"))
                .count(),
            if prior_confirmed_chunk { 10 } else { 0 }
        );
        assert_eq!(
            h.e.store().order("91__stop_loss").unwrap().status,
            safe_cex_engine::model::OrderStatus::Open
        );
        assert_eq!(
            h.failures.last().unwrap().outcome,
            Some(safe_cex_engine::Outcome::Unknown)
        );
    }
}

#[test]
fn survivor_only_restore_does_not_report_unplaced_take_profit() {
    use safe_cex_engine::write_plan::ElementResult;
    for proven in [true, false] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"}]}"#);
        place_full_position_tp(&mut h);
        let cancel = h.take("cancel-tpsl");
        h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"5","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"}]}"#);
        h.respond(
            cancel,
            r#"{"code":"0","data":[{"tpslId":"91","code":"0"}]}"#,
        );
        resume_after(&mut h, 1000.0);
        let restore = h.take("order-tpsl");
        let payload: serde_json::Value =
            serde_json::from_str(restore.body.as_deref().unwrap()).unwrap();
        assert_eq!(payload["size"], "5");
        assert_eq!(payload["slTriggerPriceType"], "mark");
        assert!(payload["tpTriggerPrice"].is_null());
        assert!(
            h.e.store()
                .orders()
                .iter()
                .all(|order| order.kind != safe_cex_engine::model::OrderType::TakeProfit)
        );
        h.respond(
            restore,
            if proven {
                r#"{"code":"0","data":{"tpslId":"191","code":"0"}}"#
            } else {
                r#"{"code":"0","data":{"tpslId":"191"}}"#
            },
        );
        let failure = h.failures.last().unwrap();
        assert_eq!(
            failure.outcome == Some(safe_cex_engine::Outcome::Unknown),
            !proven
        );
        let physical_ids = failure
            .partial
            .as_ref()
            .map_or(&[][..], |partial| partial.order_ids.as_slice());
        assert_eq!(physical_ids, if proven { &["191"][..] } else { &[][..] });
        assert!(
            h.e.store()
                .orders()
                .iter()
                .all(|order| { order.kind != safe_cex_engine::model::OrderType::TakeProfit })
        );
        let rows = failure.elements.as_ref().unwrap();
        let addition = rows
            .iter()
            .find(|row| row.element.client_order_id.as_deref() == payload["clientOrderId"].as_str())
            .unwrap();
        assert_eq!(addition.element.index, 1);
        assert!(matches!(addition.result, ElementResult::NotSent { .. }));
        assert!(
            rows.iter()
                .all(|row| !matches!(row.result, ElementResult::Placed { .. }))
        );
    }
}

#[test]
fn native_bracket_cancel_keeps_sibling_when_conditional_has_same_raw_id() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","algoId":"91","orderType":"trigger","side":"buy","size":"3","triggerPrice":"61000","state":"live"}]}"#);
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"4","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"}]}"#);
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["91__take_profit".into()],
        }),
    );
    h.collect();
    h.reply(
        "amend-tpsl",
        r#"{"code":"102014","msg":"amend refused","data":null}"#,
    );
    h.reply(
        "cancel-tpsl",
        r#"{"code":"0","data":[{"tpslId":"91","code":"0"}]}"#,
    );
    assert_eq!(
        h.e.store().order("91").unwrap().status,
        safe_cex_engine::model::OrderStatus::Open
    );
    resume_after(&mut h, 1000.0);
    let replacement = h.take("order-tpsl");
    let payload: serde_json::Value =
        serde_json::from_str(replacement.body.as_deref().unwrap()).unwrap();
    assert_eq!(payload["slTriggerPriceType"], "mark");
    assert_eq!(payload["size"], "4");
}

fn seed_distinct_bracket(h: &mut Harness, id: u32, stop: u32, size: u32) {
    h.ws(&format!(r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","tpslId":"{id}","side":"sell","size":"{size}","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","slTriggerPrice":"{stop}","slTriggerPriceType":"mark","state":"live"}}]}}"#));
}

fn cancel_distinct_take_profits(h: &mut Harness, ids: &[u32]) {
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: ids.iter().map(|id| format!("{id}__take_profit")).collect(),
        }),
    );
    h.collect();
}

#[test]
fn mixed_protection_cancel_restores_only_exact_confirmations() {
    for other in [
        "",
        r#",{"tpslId":"92","code":"102014","msg":"refused"}"#,
        r#",{"tpslId":"92","code":""}"#,
        r#",{"code":"0"}"#,
    ] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        seed_distinct_bracket(&mut h, 91, 55000, 4);
        seed_distinct_bracket(&mut h, 92, 54000, 5);
        cancel_distinct_take_profits(&mut h, &[91, 92]);
        h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"6","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slTriggerPriceType":"last","state":"live"}]}"#);
        h.reply(
            "cancel-tpsl",
            &format!(r#"{{"code":"0","data":[{{"tpslId":"91","code":"0"}}{other}]}}"#),
        );
        resume_after(&mut h, 1000.0);
        let restore = h.take("order-tpsl");
        let payload: serde_json::Value =
            serde_json::from_str(restore.body.as_deref().unwrap()).unwrap();
        assert_eq!(payload["slTriggerPrice"], "55000");
        assert_eq!(payload["size"], "6");
        assert_eq!(payload["slTriggerPriceType"], "last");
        h.respond(
            restore,
            r#"{"code":"0","data":{"tpslId":"191","code":"0"}}"#,
        );
        assert_eq!(
            h.requests
                .iter()
                .filter(|(_, path)| path.contains("/order-tpsl"))
                .count(),
            1
        );
        assert_eq!(h.e.store().order("92__stop_loss").unwrap().price, 54000.0);
        let failure = h.failures.last().unwrap();
        assert_eq!(
            failure.outcome == Some(safe_cex_engine::Outcome::Unknown),
            !other.contains("102014")
        );
    }
}

#[test]
fn failed_protection_restore_does_not_discard_other_owed_restores() {
    for response in [
        r#"{"code":"0","data":{"tpslId":"191","code":"102014","msg":"refused"}}"#,
        r#"{"code":"0","data":{"tpslId":"0","code":"0"}}"#,
        r#"{"code":"0","data":{"instId":"ETH-USDT","tpslId":"191","code":"0"}}"#,
        r#"{"code":"0","data":{"tpslId":"191"}}"#,
        r#"{"code":"102014","msg":"refused","data":null}"#,
        r#"{"code":"0","data":{"clientOrderId":"foreign","tpslId":"191","code":"0"}}"#,
        r#"{"code":"0","data":{"tpslId":" 191","code":"0"}}"#,
        "oversize",
        "malformed",
        "duplicate",
        r#"{"code":"0","data":{"tpslId":"101","code":"0"}}"#,
        "transport",
    ] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        for id in 91..102 {
            seed_distinct_bracket(&mut h, id, 55000 - (id - 91) * 100, id - 87);
        }
        cancel_distinct_take_profits(&mut h, &(91..102).collect::<Vec<_>>());
        let confirmations: Vec<_> = (91..101)
            .map(|id| serde_json::json!({"tpslId":id.to_string(),"code":"0"}))
            .collect();
        h.reply(
            "cancel-tpsl",
            &serde_json::json!({"code":"0","data":confirmations}).to_string(),
        );
        resume_after(&mut h, 1000.0);
        let first = h.take("order-tpsl");
        let client = serde_json::from_str::<serde_json::Value>(first.body.as_deref().unwrap())
            .unwrap()["clientOrderId"]
            .as_str()
            .unwrap()
            .to_owned();
        if response == "transport" {
            h.respond_status(first, 503, "Service Unavailable");
        } else {
            let reply = match response {
                "malformed" => "{".to_owned(),
                "oversize" => {
                    serde_json::json!({"code":"0","data":{"tpslId":"1".repeat(1025),"code":"0"}})
                        .to_string()
                }
                "duplicate" => r#"{"code":"0","data":{"tpslId":"192","code":"0"}}"#.to_owned(),
                _ => response.to_owned(),
            };
            h.respond(first, &reply);
            resume_after(&mut h, 350.0);
        }
        let mut duplicate_receipt = None;
        for id in 92..101 {
            let restore = h.take("order-tpsl");
            let payload: serde_json::Value =
                serde_json::from_str(restore.body.as_deref().unwrap()).unwrap();
            assert_eq!(
                payload["slTriggerPrice"],
                (55000 - (id - 91) * 100).to_string()
            );
            assert_eq!(payload["size"], (id - 87).to_string());
            if id == 92 {
                duplicate_receipt = Some(payload["clientOrderId"].as_str().unwrap().to_owned());
            }
            h.respond(
                restore,
                &serde_json::json!({"code":"0","data":{"tpslId":(id+100).to_string(),"code":"0"}})
                    .to_string(),
            );
            if id < 100 {
                resume_after(&mut h, 350.0);
            }
        }
        assert_eq!(
            h.requests
                .iter()
                .filter(|(_, path)| path.contains("cancel-tpsl"))
                .count(),
            1
        );
        assert!(h.e.store().order("101__stop_loss").is_some());
        use safe_cex_engine::write_plan::ElementResult;
        let error = h.failures.last().unwrap();
        let rows = error.elements.as_ref().unwrap();
        let first = rows
            .iter()
            .find(|row| row.element.client_order_id.as_deref() == Some(&client))
            .unwrap();
        if response.contains("102014") {
            assert!(
                matches!(&first.result, ElementResult::NotSent { error: Some(refusal) }
                if refusal.outcome == Some(safe_cex_engine::Outcome::Rejected))
            );
        } else if response == "duplicate" {
            assert!(matches!(&first.result, ElementResult::Placed { .. }));
            assert!(
                rows.iter()
                    .find(|row| row.element.client_order_id == duplicate_receipt)
                    .is_some_and(|row| matches!(row.result, ElementResult::Unknown { .. }))
            );
        } else {
            assert!(matches!(&first.result, ElementResult::Unknown { error }
                if !error.message.contains("awaiting outcome")));
        }
        assert_eq!(
            rows.iter()
                .filter(|row| matches!(row.result, ElementResult::Placed { .. }))
                .count(),
            9
        );
    }
}

#[test]
fn raw_cancel_refuses_a_same_market_cross_family_collision() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    seed_order(&mut h, "91", "");
    seed_distinct_bracket(&mut h, 91, 55000, 4);
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["91".into()],
        }),
    );
    h.collect();
    assert!(h.requests.iter().all(|(method, _)| *method == Method::Get));
    assert!(h.failures.last().unwrap().message.contains("ambiguous"));
}

#[test]
fn unrelated_raw_id_progress_does_not_veto_an_owed_native_restore() {
    for conditional in [false, true] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        if conditional {
            h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","algoId":"91","orderType":"trigger","side":"buy","size":"3","triggerPrice":"61000","state":"live"}]}"#);
        } else {
            seed_order(&mut h, "91", r#","filledSize":"2""#);
            assert!(h.e.store().order("91").unwrap().filled > 0.0);
        }
        seed_distinct_bracket(&mut h, 91, 55000, 4);
        seed_distinct_bracket(&mut h, 92, 54000, 5);
        cancel_distinct_take_profits(&mut h, &[91, 92]);
        h.reply("cancel-tpsl", r#"{"code":"0","data":[{"tpslId":"91","code":"0"},{"tpslId":"92","code":"102014","msg":"refused"}]}"#);
        if conditional {
            h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","algoId":"91","orderType":"trigger","triggerPrice":"61000","state":"effective"}]}"#);
            assert_eq!(
                h.e.store().order("91").unwrap().status,
                safe_cex_engine::model::OrderStatus::Closed
            );
        }
        resume_after(&mut h, 1000.0);
        let restore = h.take("order-tpsl");
        let payload: serde_json::Value =
            serde_json::from_str(restore.body.as_deref().unwrap()).unwrap();
        assert_eq!(payload["slTriggerPrice"], "55000");
        assert_eq!(payload["size"], "4");
    }
}

#[test]
fn full_position_tp_batch_restores_confirmed_chunk_before_later_veto() {
    let mut instruments: serde_json::Value = serde_json::from_str(INSTRUMENT).unwrap();
    let template = instruments["data"][0].clone();
    let mut orders = Vec::new();
    for n in 0..11 {
        let mut market = template.clone();
        market["instId"] = serde_json::json!(format!("ALT{n}-USDT"));
        market["baseCurrency"] = serde_json::json!(format!("ALT{n}"));
        instruments["data"].as_array_mut().unwrap().push(market);
        orders.push(serde_json::json!({"symbol":format!("ALT{n}USDT"),"type":"take_profit_market","side":"sell","amount":0,"price":65000}));
    }
    let mut h = Harness::with_instruments(&instruments.to_string());
    h.open_private();
    h.seed();
    let frame = |n| {
        format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"ALT{n}-USDT","tpslId":"{}","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","slTriggerPrice":"{}","slTriggerPriceType":"mark","state":"live"}}]}}"#,
            100 + n,
            55000 - n * 100
        )
    };
    for n in 0..11 {
        h.ws(&frame(n));
    }
    h.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: serde_json::from_value(orders.into()).unwrap(),
        }),
    );
    h.collect();
    let first = h.take("cancel-tpsl");
    let requests: Vec<serde_json::Value> =
        serde_json::from_str(first.body.as_deref().unwrap()).unwrap();
    assert_eq!(requests.len(), 10);
    let ack: Vec<_> = requests
        .iter()
        .map(|row| serde_json::json!({"instId":row["instId"],"tpslId":row["tpslId"],"code":"0"}))
        .collect();
    h.ws(&frame(0).replace(
        r#""slTriggerPriceType":"mark""#,
        r#""slTriggerPriceType":"last""#,
    ));
    h.respond(
        first,
        &serde_json::json!({"code":"0","data":ack}).to_string(),
    );
    h.ws(&frame(10).replace("54000", "53000"));
    resume_after(&mut h, 1000.0);
    for (n, row) in requests.iter().enumerate() {
        let restore = h.take("order-tpsl");
        let body: serde_json::Value =
            serde_json::from_str(restore.body.as_deref().unwrap()).unwrap();
        let id = row["tpslId"].as_str().unwrap().parse::<u32>().unwrap();
        assert_eq!(body["instId"], row["instId"]);
        assert_eq!(
            body["slTriggerPrice"],
            (55000 - (id - 100) * 100).to_string()
        );
        assert_eq!(body["tpTriggerPrice"], "65000");
        assert_eq!(
            body["slTriggerPriceType"],
            if id == 100 { "last" } else { "mark" }
        );
        h.respond(
            restore,
            &serde_json::json!({"code":"0","data":{"tpslId":(200+n).to_string(),"code":"0"}})
                .to_string(),
        );
        resume_after(&mut h, 350.0);
    }
    assert_eq!(
        h.requests
            .iter()
            .filter(|(_, path)| path.contains("cancel-tpsl"))
            .count(),
        1
    );
    assert_eq!(h.e.store().order("110__stop_loss").unwrap().price, 53000.0);
    assert!(
        h.failures
            .last()
            .unwrap()
            .message
            .contains("protection changed")
    );
}

#[test]
fn same_native_id_cancel_cleanup_is_scoped_to_instrument() {
    for both in [false, true] {
        let mut instruments: serde_json::Value = serde_json::from_str(INSTRUMENT).unwrap();
        let mut eth = instruments["data"][0].clone();
        eth["instId"] = serde_json::json!("ETH-USDT");
        eth["baseCurrency"] = serde_json::json!("ETH");
        instruments["data"].as_array_mut().unwrap().push(eth);
        let mut h = Harness::with_instruments(&instruments.to_string());
        h.open_private();
        h.modes();
        h.reply("account/positions", r#"{"code":"0","data":[]}"#);
        h.reply("balances", r#"{"code":"0","data":[]}"#);
        h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
        h.reply("orders-tpsl-pending", r#"{"code":"0","data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"4","tpTriggerPrice":"65000","state":"live"},{"instId":"ETH-USDT","tpslId":"91","side":"sell","size":"5","slTriggerPrice":"54000","slTriggerPriceType":"mark","state":"live"}]}"#);
        h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
        h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
        let mut ids = vec!["91__take_profit".into()];
        if both {
            ids.push("91__stop_loss".into());
        }
        h.handle(
            1.0,
            Event::Command(Command::CancelOrders { command: 7, ids }),
        );
        h.collect();
        let cancel = h.take("cancel-tpsl");
        let rows: Vec<serde_json::Value> =
            serde_json::from_str(cancel.body.as_deref().unwrap()).unwrap();
        assert_eq!(rows.len(), if both { 2 } else { 1 });
        let ack: Vec<_> = rows
            .iter()
            .map(|row| serde_json::json!({"instId":row["instId"],"tpslId":"91","code":"0"}))
            .collect();
        h.respond(
            cancel,
            &serde_json::json!({"code":"0","data":ack}).to_string(),
        );
        use safe_cex_engine::model::OrderStatus;
        assert_eq!(
            h.e.store().order("91__take_profit").unwrap().status,
            OrderStatus::Canceled
        );
        assert_eq!(
            h.e.store().order("91__stop_loss").unwrap().status,
            if both {
                OrderStatus::Canceled
            } else {
                OrderStatus::Open
            }
        );
    }
}

#[test]
fn guarded_cancel_reserves_capacity_for_the_whole_plan_before_dispatch() {
    for (count, rejected) in [(110, false), (111, true)] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        for id in 1000..1000 + count {
            if id == 1000 {
                h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"1000","side":"sell","size":"4","tpTriggerPrice":"65000","state":"live"}]}"#);
            } else {
                seed_distinct_bracket(&mut h, id, 55000, 4);
            }
        }
        cancel_distinct_take_profits(&mut h, &(1000..1000 + count).collect::<Vec<_>>());
        assert_eq!(
            h.requests
                .iter()
                .any(|(_, path)| path.contains("cancel-tpsl")),
            !rejected
        );
        if rejected {
            assert!(
                h.failures
                    .last()
                    .unwrap()
                    .message
                    .contains("restoration capacity")
            );
        }
    }
}

#[test]
fn cleanup_deadline_names_failed_in_flight_and_queued_restores() {
    for in_flight in [true, false] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        seed_distinct_bracket(&mut h, 91, 55000, 4);
        seed_distinct_bracket(&mut h, 92, 54000, 5);
        cancel_distinct_take_profits(&mut h, &[91, 92]);
        h.reply(
            "cancel-tpsl",
            r#"{"code":"0","data":[{"tpslId":"91","code":"0"},{"tpslId":"92","code":"0"}]}"#,
        );
        let deadline = h.now + 120_000.0;
        let timer = h
            .actions
            .iter()
            .find_map(|action| match action {
                Action::SetTimer { timer, at_ms } if *at_ms == deadline => Some(*timer),
                _ => None,
            })
            .unwrap();
        if in_flight {
            resume_after(&mut h, 1000.0);
            let _first = h.take("order-tpsl");
        }
        h.handle(deadline, Event::TimerFired { timer });
        h.collect();
        let error = h.failures.last().unwrap();
        assert!(
            error.message.contains(if in_flight {
                "BTC-USDT 91 (unconfirmed)"
            } else {
                "BTC-USDT 91 (not sent)"
            }),
            "{error:?}"
        );
        assert!(
            error.message.contains("BTC-USDT 92 (not sent)"),
            "{error:?}"
        );
        assert_eq!(
            error.protection,
            Some(safe_cex_engine::error::Protection::Unprotected)
        );
        assert_eq!(
            h.requests
                .iter()
                .filter(|(_, path)| path.ends_with("/order-tpsl"))
                .count(),
            usize::from(in_flight)
        );
    }
}
