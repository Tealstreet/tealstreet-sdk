// Rule 5 (Sam, 2026-11-20): display pins move; outcome and no-resend assertions stay.
mod support;
mod trusted;
use safe_cex_engine::model::PlaceOrderOpts;
use safe_cex_engine::{Action, Command, Event, Notice};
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
    h.reply("orders-pending", &format!(r#"{{"code":"0","data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"{filled}","price":"60000","state":"{state}","tpTriggerPrice":"65000","slTriggerPrice":"55000","attachAlgoOrders":[{{"attachTpslId":"level-1","tpTriggerPrice":"65000","slTriggerPrice":"55000"}}]}}]}}"#));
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
        h.respond_batch(request, &response.to_string());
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
                    let orders = serde_json::from_value(serde_json::json!([{"symbol":"BTCUSDT","type":kind,"side":"sell","amount":1,"price":if kind == "stop_market" { 61000 } else { 55000 },"triggerPrice":(operation != "create").then_some(61000),"reduceOnly":operation != "algo-create"}])).unwrap();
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
            h.cover_reads();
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
    assert_eq!(p[1]["slTriggerPrice"], "55000");
    assert_eq!(p[1]["tpTriggerPrice"], "65000");
    assert!(p[1].get("attachAlgoOrders").is_none(), "{p}");
    h.respond_batch(r, r#"{"code":"0","data":[{"orderId":"1","code":"0","msg":"Order placed"},{"orderId":"2","code":"0","msg":"success"}]}"#);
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
    // An order that opens stays until the read; its near-namesake is never touched.
    use safe_cex_engine::model::OrderStatus;
    assert_eq!(
        h.e.store().order("12").unwrap().status,
        OrderStatus::Canceling
    );
    assert_eq!(h.e.store().order("123").unwrap().status, OrderStatus::Open);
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
    // The type is sent too since TEAL-1252: without it BloFin resets the leg to last.
    assert_eq!(
        body,
        serde_json::json!({"instId":"BTC-USDT","tpslId":"91","newTpTriggerPrice":"66000","newTpTriggerPriceType":"index"})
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
fn split_lots_add_up_to_the_order() {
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
    assert_eq!(sizes, [333.4, 333.3, 333.3, 1.0]);
    assert!(sizes.iter().all(|s| *s <= 500.0));
    let allocated_tenths = sizes
        .iter()
        .map(|size| (size * 10.0).round() as u64)
        .sum::<u64>();
    assert_eq!(allocated_tenths, 10_010);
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
    h.respond_batch(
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
    h.accept_tpsl(r, "92");
    assert!(!done(&h));
}
#[test]
fn cancel_one_combined_leg_recreates_only_its_sibling() {
    // An unrecognised reported source recreates on last, as master did; the mark
    // default is for fresh placements only.
    for (reported, expected) in [("mark", "mark"), ("weird", "last"), ("market", "last")] {
        let sources = format!(r#""tpTriggerPriceType":"index","slTriggerPriceType":"{reported}""#);
        cancel_one_combined_leg_recreates_its_sibling_on(&sources, expected);
    }
    // The live push's generic `triggerPriceType` is not the leg's source (2026-12-18).
    cancel_one_combined_leg_recreates_its_sibling_on(
        r#""slTriggerPriceType":"mark","triggerPriceType":"last""#,
        "mark",
    );
    cancel_one_combined_leg_recreates_its_sibling_on(r#""triggerPriceType":"mark""#, "last");
}

fn cancel_one_combined_leg_recreates_its_sibling_on(sources: &str, expected: &str) {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(&r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"54900",SOURCES,"state":"live"}]}"#.replace("SOURCES", sources));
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
    assert_eq!(p["slTriggerPriceType"], expected, "{sources}: {p}");
    assert_eq!(p["slOrderPrice"], "54900");
}

/// Envelope `0` around a refused TP/SL row (`102014`, `tpslId:"0"`), the shape of Codex's
/// matrix on #4432; live refusals (2026-12-20) came as error envelopes. It fails with
/// BloFin's reason, not as an empty success (TEAL-954).
const REFUSED_TPSL_ROW: &str = r#"{"code":"0","msg":"success","data":[{"tpslId":"0","clientOrderId":"","code":"102014","msg":"Order size is below the minimum"}]}"#;

fn assert_refused_tpsl_row(h: &Harness) -> &safe_cex_engine::VenueError {
    assert!(
        !h.actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 7, .. }))),
        "a refused row must not end as a success: {:?}",
        h.actions
    );
    let [error] = h.failures.as_slice() else {
        panic!("expected one terminal failure: {:?}", h.failures);
    };
    assert!(
        error.message.contains("Order size is below the minimum"),
        "{}",
        error.message
    );
    assert_eq!(error.venue_code.as_deref(), Some("102014"));
    assert!(h.e.store().orders().iter().all(|o| o.id != "0"));
    error
}

#[test]
fn a_refused_tpsl_placement_row_fails_the_command() {
    for single in [false, true] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        place(
            &mut h,
            r#"[{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":54000}]"#,
        );
        let request = h.take("order-tpsl");
        let response = if single {
            REFUSED_TPSL_ROW
                .replace(r#""data":[{"#, r#""data":{"#)
                .replace("}]}", "}}")
        } else {
            REFUSED_TPSL_ROW.to_owned()
        };
        h.respond(request, &response);
        let error = assert_refused_tpsl_row(&h);
        assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
        assert_eq!(error.protection, None);
        assert!(
            h.pending
                .iter()
                .all(|r| r.method == safe_cex_engine::Method::Get)
        );
    }
}

const WHOLE_POSITION_TPSL_REFUSAL: &str = "TP/SL orders for the entire position are already set";

#[test]
fn duplicate_whole_position_stop_is_definitively_refused() {
    use safe_cex_engine::{ErrorKind, Outcome, write_plan::ElementResult};
    use serde_json::json;

    // `None` is the live reply (2026-12-22): the envelope alone, with no `data` key.
    for (envelope, data) in [
        ("102114", None),
        ("102114", Some(json!(null))),
        ("102114", Some(json!({"tpslId":"0","code":"102114"}))),
        (
            "0",
            Some(json!({"tpslId":"0","code":"102114","msg":WHOLE_POSITION_TPSL_REFUSAL})),
        ),
        (
            "1",
            Some(json!([{"tpslId":"0","code":"102114","msg":WHOLE_POSITION_TPSL_REFUSAL}])),
        ),
    ] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slOrderPrice":"-1","state":"live"}]}"#);
        let before = h.e.store().orders().to_vec();
        assert_eq!(before.len(), 1);
        place(
            &mut h,
            r#"[{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"reduceOnly":true,"price":54000}]"#,
        );
        let request = h.take("order-tpsl");
        let body: serde_json::Value =
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["size"], "-1");
        let message = if envelope == "102114" {
            WHOLE_POSITION_TPSL_REFUSAL
        } else {
            ""
        };
        let mut reply = json!({"code":envelope,"msg":message});
        if let Some(data) = data {
            reply["data"] = data;
        }
        h.respond(request, &reply.to_string());

        let [error] = h.failures.as_slice() else {
            panic!("expected one placement refusal: {:?}", h.failures);
        };
        assert_eq!(error.outcome, Some(Outcome::Rejected), "{error:?}");
        assert_eq!(error.kind, Some(ErrorKind::Rejected));
        assert_eq!(error.venue_code.as_deref(), Some("102114"));
        assert!(error.message.contains(WHOLE_POSITION_TPSL_REFUSAL));
        assert!(!error.message.contains("confirm this change"));
        let elements = error.elements.as_deref().unwrap();
        assert_eq!(elements.len(), 1);
        assert!(matches!(elements[0].result, ElementResult::NotSent { .. }));
        assert!(!h.actions.iter().any(
            |action| matches!(action, Action::Notice(Notice::Event(event)) if event.code == "order.outcome_unknown")
        ));
        assert_eq!(
            serde_json::to_value(h.e.store().orders()).unwrap(),
            serde_json::to_value(&before).unwrap()
        );
        assert!(
            h.pending
                .iter()
                .all(|r| r.method == safe_cex_engine::Method::Get)
        );
    }
}

#[test]
fn duplicate_whole_position_stop_code_cannot_override_unproven_placement() {
    use safe_cex_engine::{Outcome, write_plan::ElementResult};
    use serde_json::json;

    let refused_row = json!({"tpslId":"0","code":"102114","msg":WHOLE_POSITION_TPSL_REFUSAL});
    let accepted_row = json!({"tpslId":"123","code":"0","msg":"success"});
    for (status, envelope, data) in [
        (200, "102114", accepted_row.clone()),
        (200, "102114", json!({"tpslId":"123","code":"102014"})),
        (
            200,
            "0",
            json!({"tpslId":"0","code":"102114","clientOrderId":"another-order"}),
        ),
        (
            200,
            "0",
            json!({"tpslId":"123","code":"102114","msg":WHOLE_POSITION_TPSL_REFUSAL}),
        ),
        (200, "2", refused_row.clone()),
        (
            200,
            "2",
            json!({"tpslId":"0","code":"\"102114\"","msg":WHOLE_POSITION_TPSL_REFUSAL}),
        ),
        (200, "2", json!([accepted_row, refused_row])),
        (200, "103013", refused_row),
        (429, "102114", json!(null)),
        (503, "102114", json!(null)),
    ] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        place(
            &mut h,
            r#"[{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":54000}]"#,
        );
        let request = h.take("order-tpsl");
        let body = json!({"code":envelope,"msg":WHOLE_POSITION_TPSL_REFUSAL,"data":data});
        h.respond_status(request, status, &body.to_string());
        let error = h.failures.last().unwrap();
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{status} {body}");
        let elements = error.elements.as_deref().unwrap();
        assert_eq!(elements.len(), 1);
        assert!(matches!(elements[0].result, ElementResult::Unknown { .. }));
        assert!(
            error
                .partial
                .as_ref()
                .is_none_or(|p| p.order_ids.is_empty()),
            "{status} {body}"
        );
        assert!(!h.actions.iter().any(|action| matches!(
            action,
            Action::Notice(Notice::Event(event))
                if event.code == "order.outcome_unknown"
                    && event.fields.iter().any(|(key, value)| *key == "placedOrderIds"
                        && value.as_str().is_some_and(|ids| !ids.is_empty()))
        )));
    }
}

#[test]
fn duplicate_whole_position_code_does_not_prove_a_sized_stop_was_refused() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    place(
        &mut h,
        r#"[{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":1,"price":54000}]"#,
    );
    let request = h.take("order-tpsl");
    h.respond(
        request,
        r#"{"code":"102114","msg":"TP/SL orders for the entire position are already set.","data":null}"#,
    );
    assert_eq!(
        h.failures.last().unwrap().outcome,
        Some(safe_cex_engine::Outcome::Unknown)
    );
}

const COMBINED_TPSL_91: &str = r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"54900","state":"live"}]}"#;

/// Cancels `ids` and answers each call in turn: the TP/SL amend refused, the TP/SL cancel
/// acknowledged, the stop's put-back with `put_back`, and any other call with `other`.
fn cancel_with_refused_put_back(
    ids: &[&str],
    put_back: (u16, &str),
    other: (u16, &str),
) -> Harness {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(COMBINED_TPSL_91);
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","algoId":"78","orderType":"trigger","side":"buy","size":"3","triggerPrice":"61000","orderPrice":"60900","triggerPriceType":"mark","marginMode":"isolated","positionSide":"long","state":"live"}]}"#);
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: ids.iter().map(|id| (*id).to_owned()).collect(),
        }),
    );
    h.collect();
    for _ in 0..20 {
        let Some(index) = h
            .pending
            .iter()
            .position(|r| r.method == safe_cex_engine::Method::Post)
        else {
            let pause = h.actions.iter().rev().find_map(|a| match a {
                Action::SetTimer { at_ms, .. } if *at_ms > h.now => Some(*at_ms - h.now),
                _ => None,
            });
            match pause {
                Some(pause) if pause <= 1000.0 => {
                    resume_after(&mut h, pause);
                    continue;
                }
                _ => break,
            }
        };
        let request = h.pending.remove(index);
        let (status, body) = if request.url.contains("amend-tpsl") {
            (
                200,
                r#"{"code":"102014","msg":"amend refused","data":null}"#,
            )
        } else if request.url.contains("cancel-tpsl") {
            (
                200,
                r#"{"code":"0","data":[{"tpslId":"91","code":"0","msg":null}]}"#,
            )
        } else if request.url.contains("order-tpsl") {
            put_back
        } else {
            other
        };
        h.respond_status(request, status, body);
    }
    h
}

/// A put-back after an acknowledged cancel refused, as a row under envelope `0`, as
/// BloFin's error envelope or as an HTTP 400: the kept leg is gone, and the command says
/// so once beside its account and marks the position unprotected (TEAL-954).
#[test]
fn a_refused_put_back_after_an_acknowledged_cancel_reports_the_leg_gone() {
    let refused = r#"{"code":"102014","msg":"Order size is below the minimum","data":null}"#;
    for (put_back, reason) in [
        ((200, REFUSED_TPSL_ROW), ""),
        ((200, refused), "BloFin placement 102014: "),
        ((400, refused), "BloFin HTTP 400: "),
    ] {
        let h = cancel_with_refused_put_back(&["91__take_profit"], put_back, (200, ""));
        let error = assert_refused_tpsl_row(&h);
        let message = &error.message;
        assert!(
            message.contains("BloFin refused the orders for BTCUSDT"),
            "{message}"
        );
        assert_eq!(
            message
                .matches("Your BTCUSDT long position has no stop")
                .count(),
            1,
            "{message}"
        );
        assert_eq!(
            error.protection,
            Some(safe_cex_engine::error::Protection::Unprotected),
            "{message}"
        );
        // The pair is gone, so the refused removal of its take profit is no longer news.
        assert_eq!(
            message,
            &format!(
                "BloFin refused the orders for BTCUSDT: {reason}Order size is below the minimum; Your BTCUSDT long position has no stop: the previous stop was cancelled and its replacement was declined"
            ),
            "{put_back:?}"
        );
        let elements = error.elements.as_ref().expect("a row for the leg");
        assert!(
            matches!(
                elements[0].result,
                safe_cex_engine::write_plan::ElementResult::Applied { .. }
            ),
            "{elements:?}"
        );
    }
}

/// A later call of unknown outcome, sealed by the engine or by BloFin's own Unknown,
/// still names the refused put-back's leg gone, once and as declined (TEAL-954).
#[test]
fn a_refused_put_back_is_named_gone_on_an_unknown_ending() {
    for other in [
        (500, "Internal Server Error"),
        (
            200,
            r#"{"code":"0","data":[{"algoId":"78","code":"103013","msg":"internal failure"}]}"#,
        ),
    ] {
        let h = cancel_with_refused_put_back(
            &["91__take_profit", "78"],
            (200, REFUSED_TPSL_ROW),
            other,
        );
        let error = h.failures.last().expect("the command fails");
        let message = &error.message;
        assert_eq!(
            error.outcome,
            Some(safe_cex_engine::Outcome::Unknown),
            "{message}"
        );
        assert_eq!(
            message
                .matches("Your BTCUSDT long position has no stop: the previous stop was cancelled and its replacement was declined")
                .count(),
            1,
            "{message}"
        );
        assert!(
            !message.contains("replacement wasn’t confirmed"),
            "{message}"
        );
    }
}

/// A held leg is not named gone while another put-back carrying it may have placed it
/// (TEAL-954): two whole stops merge the same take profit, the first is refused and the
/// second's outcome is unknown.
#[test]
fn a_refused_put_back_does_not_name_a_leg_another_put_back_may_carry() {
    for second in [
        (502, "Bad Gateway".to_owned()),
        (
            200,
            r#"{"code":"0","data":[{"tpslId":"0","code":"103013","msg":"internal failure"}]}"#
                .to_owned(),
        ),
    ] {
        let mut h = alt_markets(1);
        held_take_profit(&mut h, 0, 300);
        place_orders(
            &mut h,
            vec![
                full_stop(0),
                serde_json::json!({"symbol":"ALT0USDT","type":"stop_market","side":"sell","amount":0,"price":54000}),
            ],
        );
        let mut placements = 0;
        for _ in 0..20 {
            let Some(index) = h.pending.iter().position(|r| r.url.contains("tpsl")) else {
                let pause = h.actions.iter().rev().find_map(|a| match a {
                    Action::SetTimer { at_ms, .. } if *at_ms > h.now => Some(*at_ms - h.now),
                    _ => None,
                });
                match pause {
                    Some(pause) if pause <= 1000.0 => {
                        resume_after(&mut h, pause);
                        continue;
                    }
                    _ => break,
                }
            };
            let request = h.pending.remove(index);
            if request.url.contains("cancel-tpsl") {
                h.respond(
                    request,
                    r#"{"code":"0","data":[{"tpslId":"300","code":"0"}]}"#,
                );
            } else {
                placements += 1;
                if placements == 1 {
                    h.respond(request, REFUSED_TPSL_ROW);
                } else {
                    h.respond_status(request, second.0, &second.1);
                }
            }
        }
        assert_eq!(placements, 2, "{second:?}");
        let error = h.failures.last().expect("the command fails");
        assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
        assert!(
            !error.message.contains("has no take profit"),
            "{second:?}: {}",
            error.message
        );
    }
}

/// A cancel that found the TP/SL order already gone removed it rather than cancelling it:
/// its refused put-back does not call the leg cancelled or the position unprotected.
#[test]
fn a_refused_put_back_after_an_already_gone_cancel_names_no_leg_gone() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(COMBINED_TPSL_91);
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
        r#"{"code":"0","data":[{"tpslId":"91","code":"1000","msg":"gone"}]}"#,
    );
    for _ in 0..3 {
        if let Some(index) = h.pending.iter().position(|r| r.url.contains("order-tpsl")) {
            let request = h.pending.remove(index);
            h.respond(request, REFUSED_TPSL_ROW);
            break;
        }
        let Some(pause) = h.actions.iter().rev().find_map(|a| match a {
            Action::SetTimer { at_ms, .. } if *at_ms > h.now => Some(*at_ms - h.now),
            _ => None,
        }) else {
            break;
        };
        resume_after(&mut h, pause);
    }
    let error = h.failures.last().expect("the command fails");
    assert!(!error.message.contains("has no stop"), "{}", error.message);
    assert_eq!(error.protection, None);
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
    h.reply("orders-pending",r#"{"code":"0","data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"4","price":"60000","state":"partially_filled","tpTriggerPrice":"65000","slTriggerPrice":"55000"}]}"#);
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
    assert_eq!(p[0]["slTriggerPrice"], "55000");
    assert!(p[0].get("attachAlgoOrders").is_none(), "{p}");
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
    h.respond_batch(r, r#"{"code":"0","data":[{"orderId":"13","code":"0"}]}"#);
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
        scripts_usdc: false,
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
        h.respond_batch(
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
    h.reply_batch(r#"{"code":"0","data":[{"orderId":"ack-only","code":"0","msg":"success"}]}"#);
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
            if place_path == "order-tpsl" {
                h.accept_tpsl(placed, "retained");
            } else {
                h.respond(
                    placed,
                    &format!(r#"{{"code":"0","data":{{"{id_field}":"retained","code":"0"}}}}"#),
                );
            }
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
fn an_empty_cancel_all_after_an_ambiguous_placement_ack_says_the_order_may_be_open() {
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
        h.actions.iter().any(
            |a| matches!(a, Action::Notice(Notice::CommandFailed { command: 8, error })
                if error.message.contains("may still be open"))
        ),
        "successful empty ACK does not prove placement absence"
    );
}

#[test]
fn cancellation_missing_from_store_errors_before_any_write() {
    use safe_cex_engine::model::{Order, OrderSide, OrderStatus, OrderType};
    use safe_cex_engine::{Action, Notice};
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
            ids: vec!["456".into()],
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
fn mixed_unknown_cancel_keeps_the_ack_route_and_names_the_missing_order() {
    for cached_first in [false, true] {
        let mut h = Harness::new();
        h.seed();
        place(
            &mut h,
            r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":60000,"clientOrderId":"Pending1"}]"#,
        );
        h.reply_batch(r#"{"code":"0","data":[{"orderId":"ack-only","code":"0","msg":"success"}]}"#);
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
        let cancel = h.take("cancel-batch-orders");
        let payload: serde_json::Value =
            serde_json::from_str(cancel.body.as_deref().unwrap()).unwrap();
        assert_eq!(payload.as_array().unwrap().len(), 1);
        assert_eq!(payload[0]["orderId"], "ack-only");
        h.respond(
            cancel,
            r#"{"code":"0","data":[{"orderId":"ack-only","code":"103013","msg":"busy"}]}"#,
        );
        assert!(
            h.pending
                .iter()
                .all(|request| request.method == safe_cex_engine::Method::Get)
        );
        assert!(h.actions.iter().any(|action| matches!(
            action,
            Action::Notice(Notice::CommandFailed { command: 991, error })
                if error.legacy_text().contains("missing") && error.legacy_text().contains("isn’t in your open orders list")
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
        let body = if status == 200 && body.contains(r#""data":[{"#) {
            batch_placement_ack(&r, body)
        } else {
            body.to_owned()
        };
        h.handle(
            2.0,
            Event::HttpResponse {
                request: r.id,
                response: Response {
                    status,
                    headers: "",
                    body: &body,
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
    assert_eq!(p[0]["tpTriggerPrice"], "65000");
    assert_eq!(p[0]["slTriggerPrice"], "55000.1");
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
    for (reply, has_row) in [
        (
            r#"{"code":"102143","msg":"position selection required","data":[]}"#,
            false,
        ),
        (
            r#"{"code":"0","data":[{"orderId":"","code":"102143","msg":"position selection required"}]}"#,
            true,
        ),
    ] {
        let mut h = Harness::new();
        h.seed();
        place(
            &mut h,
            r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":60000}]"#,
        );
        let r = h.take("batch-orders");
        if has_row {
            h.respond_batch(r, reply);
        } else {
            h.respond(r, reply);
        }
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
    // The gone one is not proven cancelled: it may have filled (TEAL-1262).
    let applied: Vec<_> = error
        .elements
        .as_ref()
        .unwrap()
        .iter()
        .map(|row| {
            matches!(
                row.result,
                safe_cex_engine::write_plan::ElementResult::Applied { .. }
            )
        })
        .collect();
    assert_eq!(applied, [false, true]);
    // It stays listed until the order read answers (TEAL-1279).
    assert_eq!(
        h.e.store().order("1000171264712").unwrap().status,
        safe_cex_engine::model::OrderStatus::Canceling
    );
}

/// BloFin documents 1000 as an order already cancelled: without the ambiguous text it is
/// the proof, and nothing is read (TEAL-1262).
#[test]
fn a_cancel_answered_already_cancelled_reads_nothing() {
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
    h.reply(
        "cancel-batch-orders",
        r#"{"code":"1","data":[{"orderId":"12","code":"1000"}]}"#,
    );
    assert!(
        h.actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 7, .. })))
    );
    assert!(!h.pending.iter().any(|r| r.url.contains("order-detail")));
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

// TEAL-868 PR 1: protection is re-checked when the cancel is released.
#[test]
fn tp_removal_fallback_rechecks_size_at_http_release() {
    // Whether the kept stop resizes after the amend refusal, or ends while it is outstanding.
    for (changed, ended) in [
        (true, None),
        (false, None),
        (true, Some("canceled")),
        (true, Some("effective")),
    ] {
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
        if let Some(state) = ended {
            h.ws(&bracket.replace(r#""state":"live""#, &format!(r#""state":"{state}""#)));
        }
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
        if ended.is_some() {
            h.collect();
        } else if changed {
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
        assert!(
            !h.requests
                .iter()
                .any(|(_, path)| path.contains("order-tpsl"))
                || !changed
        );
        if changed && ended.is_none() {
            assert_eq!(h.e.store().order("91__stop_loss").unwrap().amount, 0.005);
        }
        if changed {
            let error = h.failures.last().expect("command 7 ends");
            assert!(error.message.contains("amend refused"), "{}", error.message);
            assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
        } else {
            assert!(h.failures.is_empty());
        }
    }
}

/// The shared cancel is vetoed whole, so each bracket is tried by itself: BloFin removes
/// the one leg, which leaves the other in place however it changed (TEAL-1306).
fn each_leg_goes_alone(h: &mut Harness, case: &str) {
    h.collect();
    let sent: Vec<_> = (h.requests.iter())
        .filter(|(method, _)| *method == safe_cex_engine::Method::Post)
        .collect();
    assert!(
        sent.len() == 1 && sent[0].1.ends_with("/amend-tpsl"),
        "{case}: {sent:?}"
    );
}

#[test]
fn multi_id_cancel_rechecks_survivor_size_and_position_at_release() {
    let bracket = r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"4","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"}]}"#;
    for (field, change) in [
        (r#""size":"4""#, r#""size":"5""#),
        (r#""positionSide":"net""#, r#""positionSide":"long""#),
        (r#""marginMode":"cross""#, r#""marginMode":"isolated""#),
        (
            r#""state":"live""#,
            r#""clientOrderId":"tsother","state":"live""#,
        ),
        (
            r#""slTriggerPriceType":"mark""#,
            r#""slTriggerPriceType":"last""#,
        ),
        (
            r#""slTriggerPrice":"55000""#,
            r#""slTriggerPrice":"55000","slOrderPrice":"54900""#,
        ),
        (r#""state":"live""#, r#""state":"canceled""#),
        (r#""side":"sell""#, r#""side":"buy""#),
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
            each_leg_goes_alone(&mut h, field);
        }
    }
}

/// The take-profit kept when its stop is cancelled is checked the same way.
#[test]
fn a_kept_take_profit_is_rechecked_at_cancel_release() {
    let bracket = r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"4","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpTriggerPriceType":"last","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"}]}"#;
    for (field, change) in [
        (r#""tpTriggerPrice":"65000""#, r#""tpTriggerPrice":"65100""#),
        (
            r#""tpTriggerPriceType":"last""#,
            r#""tpTriggerPriceType":"mark""#,
        ),
        (
            r#""tpTriggerPrice":"65000""#,
            r#""tpTriggerPrice":"65000","tpOrderPrice":"65100""#,
        ),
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
                ids: vec!["91__stop_loss".into(), "92__stop_loss".into()],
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
        if !field.is_empty() {
            each_leg_goes_alone(&mut h, field);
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
    assert!(
        h.requests
            .iter()
            .all(|(method, _)| *method == safe_cex_engine::Method::Get)
    );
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
fn every_cancel_chunk_goes_when_its_own_kept_legs_hold() {
    let frame = |id, size| {
        format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","tpslId":"{id}","side":"sell","size":"{size}","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"}}]}}"#
        )
    };
    // Whether the second chunk's kept stop resizes: never, before the first chunk is
    // released, or once the first chunk is acknowledged; or it ends then.
    for (case, chunks_sent) in [
        ("unchanged", 2),
        ("before first", 0),
        ("after first", 1),
        ("ended after first", 1),
    ] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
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
        if case == "before first" {
            h.ws(&frame(110, 5));
        }
        h.collect();
        // The first chunk's legs read cancelled once it is acknowledged; that alone
        // does not refuse the next chunk. Each chunk's put-backs go before the next.
        let mut restore = 200;
        for (n, ids) in [100..110, 110..111]
            .into_iter()
            .enumerate()
            .take(chunks_sent)
        {
            let count = ids.len();
            let request = h.take("cancel-tpsl");
            let replies: Vec<_> = ids
                .map(|id| serde_json::json!({"tpslId": id.to_string(), "code": "0"}))
                .collect();
            h.respond(
                request,
                &serde_json::json!({"code":"0", "data":replies}).to_string(),
            );
            if case == "after first" && n == 0 {
                h.ws(&frame(110, 5));
            }
            if case == "ended after first" && n == 0 {
                h.ws(&frame(110, 4).replace(r#""state":"live""#, r#""state":"canceled""#));
            }
            resume_after(&mut h, 1000.0);
            for _ in 0..count {
                let request = h.take("order-tpsl");
                h.accept_tpsl(request, restore);
                restore += 1;
                if restore < 211 {
                    resume_after(&mut h, 350.0);
                }
            }
        }
        let cancels = h
            .requests
            .iter()
            .filter(|(_, path)| path.contains("cancel-tpsl"))
            .count();
        assert_eq!(cancels, chunks_sent, "{case}");
        // A refused later chunk leaves the first chunk's ten stops put back, and none for 110.
        let restores = h
            .requests
            .iter()
            .filter(|(_, path)| path.contains("order-tpsl"))
            .count();
        assert_eq!(restores, [0, 10, 11][chunks_sent], "{case}");
        if case == "unchanged" {
            assert_eq!(restore, 211);
            assert!(h.failures.is_empty(), "{:?}", h.failures.last());
        } else if case == "before first" {
            each_leg_goes_alone(&mut h, case);
        } else {
            assert!(
                h.failures
                    .last()
                    .is_some_and(|e| e.message.contains("protection changed")),
                "{case}"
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
        // Each bracket's stop is its own price, so a put-back names its bracket.
        let frame = |id: u32, size| {
            format!(
                r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","tpslId":"{id}","side":"sell","size":"{size}","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","slTriggerPrice":"{}","slTriggerPriceType":"mark","state":"live"}}]}}"#,
                55000 - (id - 100) * 10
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
            assert_eq!(
                placement["slTriggerPrice"],
                (55000 - (id - 200) * 10).to_string()
            );
            assert_eq!(placement["slTriggerPriceType"], "mark");
            assert!(placement.get("tpTriggerPrice").is_none());
            h.accept_tpsl(request, id);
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
                .any(|request| request.method == safe_cex_engine::Method::Post)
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
    // A plain order in the batch puts nothing back, so it goes first, needing no cancel.
    orders.push(serde_json::json!({"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":60000}));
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
    h.reply_batch(r#"{"code":"0","data":[{"orderId":"55","code":"0"}]}"#);
    resume_after(&mut h, 350.0);
    let first = h.take("cancel-tpsl");
    let requests: Vec<serde_json::Value> =
        serde_json::from_str(first.body.as_deref().unwrap()).unwrap();
    assert_eq!(requests.len(), 10);
    let ack: Vec<_> = requests
        .iter()
        .map(|row| serde_json::json!({"instId":row["instId"],"tpslId":row["tpslId"],"code":"0"}))
        .collect();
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
        assert_eq!(body["slTriggerPriceType"], "mark");
        h.accept_tpsl(restore, 200 + n);
        resume_after(&mut h, 350.0);
    }
    assert_eq!(
        h.requests
            .iter()
            .filter(|(_, path)| path.contains("cancel-tpsl"))
            .count(),
        1
    );
    assert_eq!(
        h.requests
            .iter()
            .filter(|(_, path)| path.ends_with("/trade/batch-orders"))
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
fn a_cancelled_plain_order_is_read_back_before_any_put_back() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","price":"60000","state":"live"}]}"#);
    for id in 100..111 {
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","tpslId":"{id}","side":"sell","size":"4","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"}}]}}"#
        ));
    }
    let mut ids: Vec<String> = (100..111).map(|id| format!("{id}__take_profit")).collect();
    ids.push("12".into());
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders { command: 7, ids }),
    );
    h.collect();
    h.reply(
        "cancel-batch-orders",
        r#"{"code":"0","data":[{"orderId":"12","code":"0","msg":null}]}"#,
    );
    assert!(h.pending.is_empty());
    // Master reads the plain order as cancelled after both take-profit chunks' pauses, before
    // it puts anything back; here the read goes first, after that same window.
    resume_after(&mut h, 350.0 + 1000.0 + 1000.0);
    assert!(
        !h.requests
            .iter()
            .any(|(_, path)| path.contains("order-tpsl") || path.contains("cancel-tpsl"))
    );
    h.reply(
        "order-detail",
        r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","state":"canceled","filledSize":"0"}}"#,
    );
    let replies: Vec<_> = (100..110)
        .map(|id| serde_json::json!({"tpslId": id.to_string(), "code": "0"}))
        .collect();
    h.reply(
        "cancel-tpsl",
        &serde_json::json!({"code":"0", "data":replies}).to_string(),
    );
    resume_after(&mut h, 1000.0);
    let restore = h.take("order-tpsl");
    let body: serde_json::Value = serde_json::from_str(restore.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["slTriggerPrice"], "55000");
}

#[test]
fn a_merge_over_two_held_legs_in_one_chunk_goes_as_master_sends_it() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    let take_profit = r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"66000","state":"live"}]}"#;
    h.ws(take_profit);
    h.ws(&take_profit.replace("91", "92"));
    let orders = serde_json::from_str(
        r#"[{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":55000}]"#,
    )
    .unwrap();
    h.handle(
        1.0,
        Event::Command(Command::PlaceOrders { command: 7, orders }),
    );
    h.collect();
    let cancel = h.take("cancel-tpsl");
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(cancel.body.as_deref().unwrap()).unwrap();
    assert_eq!(rows.len(), 2);
    h.respond(
        cancel,
        r#"{"code":"0","data":[{"tpslId":"91","code":"0"},{"tpslId":"92","code":"0"}]}"#,
    );
    resume_after(&mut h, 1000.0);
    let merged: serde_json::Value =
        serde_json::from_str(h.take("order-tpsl").body.as_deref().unwrap()).unwrap();
    assert_eq!(merged["slTriggerPrice"], "55000");
    assert_eq!(merged["tpTriggerPrice"], "66000");
    assert!(h.failures.is_empty());
}

/// ALT markets 0..n, and a held whole-position take-profit on one of them.
fn alt_markets(n: usize) -> Harness {
    alt_markets_with(n, None)
}
fn alt_markets_with(n: usize, fill: Option<safe_cex_engine::entropy::Fill>) -> Harness {
    let mut instruments: serde_json::Value = serde_json::from_str(INSTRUMENT).unwrap();
    let template = instruments["data"][0].clone();
    for n in 0..n {
        let mut market = template.clone();
        market["instId"] = serde_json::json!(format!("ALT{n}-USDT"));
        market["baseCurrency"] = serde_json::json!(format!("ALT{n}"));
        instruments["data"].as_array_mut().unwrap().push(market);
    }
    let mut h = match fill {
        Some(fill) => Harness::with_instruments_and_signing_entropy(&instruments.to_string(), fill),
        None => Harness::with_instruments(&instruments.to_string()),
    };
    h.open_private();
    h.seed();
    h
}
fn held_take_profit(h: &mut Harness, alt: usize, id: usize) {
    h.ws(&format!(
        r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"ALT{alt}-USDT","tpslId":"{id}","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"66000","state":"live"}}]}}"#
    ));
}
fn full_stop(alt: usize) -> serde_json::Value {
    serde_json::json!({"symbol":format!("ALT{alt}USDT"),"type":"stop_market","side":"sell","amount":0,"price":55000})
}
fn place_orders(h: &mut Harness, orders: Vec<serde_json::Value>) {
    h.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: serde_json::from_value(orders.into()).unwrap(),
        }),
    );
    h.collect();
}
/// Answers every cancel and placement in turn; returns each cancel body's tpslIds.
fn answer_all(h: &mut Harness) -> Vec<Vec<String>> {
    answer_requests(h).0
}
/// The same, also returning each placement's instId in order.
fn answer_requests(h: &mut Harness) -> (Vec<Vec<String>>, Vec<String>) {
    let mut cancels = Vec::new();
    let mut placed = Vec::new();
    for n in 0..100 {
        let Some(index) = h.pending.iter().position(|r| r.url.contains("tpsl")) else {
            let pause = h.actions.iter().rev().find_map(|a| match a {
                Action::SetTimer { at_ms, .. } if *at_ms > h.now => Some(*at_ms - h.now),
                _ => None,
            });
            match pause {
                Some(pause) if pause <= 1000.0 => {
                    resume_after(h, pause);
                    continue;
                }
                _ => break,
            }
        };
        let request = h.pending.remove(index);
        let body: serde_json::Value =
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        if request.url.contains("cancel-tpsl") {
            let ids: Vec<String> = body
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["tpslId"].as_str().unwrap().to_owned())
                .collect();
            let rows: Vec<_> = ids
                .iter()
                .map(|id| serde_json::json!({"tpslId":id,"code":"0"}))
                .collect();
            h.respond(
                request,
                &serde_json::json!({"code":"0","data":rows}).to_string(),
            );
            cancels.push(ids);
        } else {
            placed.push(body["instId"].as_str().unwrap().to_owned());
            h.accept_tpsl(request, 900 + n);
        }
    }
    (cancels, placed)
}

/// Two held legs one merge cancels in different chunks: master's chunks are never
/// repacked, so they are withheld whole with every merge that needs them. The command's
/// sized stop still goes, and every ending names the withheld symbols (TEAL-868).
#[test]
fn a_merge_split_across_cancel_chunks_withholds_both_chunks() {
    for mode in ["accepted", "refused", "unavailable", "row refused"] {
        let sized_refused = mode != "accepted";
        let mut h = alt_markets(10);
        for n in 1..10 {
            held_take_profit(&mut h, n, 300 + n);
        }
        held_take_profit(&mut h, 0, 390);
        held_take_profit(&mut h, 0, 391);
        // A sized stop first, then nine single merges; ALT0's merge cancels the 10th and 11th.
        let mut orders = vec![
            serde_json::json!({"symbol":"ALT0USDT","type":"stop_market","side":"sell","amount":2,"price":53000}),
        ];
        orders.extend((1..10).map(full_stop));
        orders.push(full_stop(0));
        place_orders(&mut h, orders);
        let sized = h.take("order-tpsl");
        let body: serde_json::Value = serde_json::from_str(sized.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["slTriggerPrice"], "53000");
        if mode == "refused" {
            h.respond(
                sized,
                r#"{"code":"102014","msg":"order refused","data":null}"#,
            );
        } else if mode == "unavailable" {
            h.respond_status(sized, 503, "Service Unavailable");
        } else if mode == "row refused" {
            h.respond(
                sized,
                r#"{"code":"0","data":{"tpslId":"500","code":"102014","msg":"order refused"}}"#,
            );
        } else {
            h.accept_tpsl(sized, "500");
        }
        assert!(answer_all(&mut h).is_empty());
        assert_eq!(
            h.requests
                .iter()
                .filter(|(_, path)| path.contains("order-tpsl"))
                .count(),
            1
        );
        for id in [301, 309, 390, 391] {
            assert!(h.e.store().order(&format!("{id}__take_profit")).is_some());
        }
        let symbols: Vec<String> = (1..10).chain([0]).map(|n| format!("ALT{n}USDT")).collect();
        let withheld = format!(
            "BloFin shows more than one whole-position TP/SL to merge, so the orders for {} were not sent.",
            symbols.join(", ")
        );
        let message = &h
            .failures
            .last()
            .expect("the withheld merges end the command")
            .message;
        // A refused or unconfirmed sized stop still carries the withheld symbols beside its
        // own text, on the engine's terminal as on the venue's.
        if sized_refused {
            assert!(
                message.contains(withheld.trim_end_matches('.')),
                "{mode}: {message}"
            );
            let own = if mode == "unavailable" {
                "didn’t confirm"
            } else {
                "order refused"
            };
            assert!(message.contains(own), "{mode}: {message}");
        } else {
            assert_eq!(*message, format!("{withheld} Check Open Orders."));
        }
    }
}

/// A withheld chunk stands for a chunk that failed in master's order: the chunks before
/// it go as master sends them, byte for byte, with their put-backs, and every later chunk
/// is withheld too, with each merge that needs it (TEAL-868).
#[test]
fn a_split_merge_withholds_every_later_chunk() {
    let mut h = alt_markets(31);
    for n in 1..31 {
        held_take_profit(&mut h, n, 300 + n);
    }
    held_take_profit(&mut h, 0, 390);
    held_take_profit(&mut h, 0, 391);
    // cancel_ids: ALT1..19, 390, 391, ALT20..30: chunks [301..310], [311..319, 390],
    // [391, 320..328], [329, 330]. ALT0 splits chunks 1 and 2; chunk 3 follows them.
    let mut orders: Vec<_> = (1..20).map(full_stop).collect();
    orders.push(full_stop(0));
    orders.extend((20..31).map(full_stop));
    place_orders(&mut h, orders);
    let cancels = answer_all(&mut h);
    assert_eq!(
        cancels,
        vec![(301..311).map(|id| id.to_string()).collect::<Vec<_>>()]
    );
    assert_eq!(
        h.requests
            .iter()
            .filter(|(_, path)| path.contains("order-tpsl"))
            .count(),
        10
    );
    for id in [311, 329, 330, 390, 391] {
        assert!(h.e.store().order(&format!("{id}__take_profit")).is_some());
    }
    let symbols: Vec<String> = (11..20)
        .chain([0])
        .chain(20..31)
        .map(|n| format!("ALT{n}USDT"))
        .collect();
    assert_eq!(
        h.failures.last().unwrap().message,
        format!(
            "BloFin shows more than one whole-position TP/SL to merge, so the orders for {} were not sent. Check Open Orders.",
            symbols.join(", ")
        )
    );
}

/// A merge whose held leg an acknowledged chunk already cancelled is still sent when a
/// later chunk is refused for a changed leg: only put-backs needing an unsent chunk are
/// dropped, and they are named (TEAL-868).
#[test]
fn a_refused_later_chunk_still_sends_put_backs_of_acknowledged_chunks() {
    for (change, ended) in [
        ("\"size\":\"3\",\"state\":\"live\"", false),
        ("\"size\":\"-1\",\"state\":\"canceled\"", true),
    ] {
        let mut h = alt_markets(11);
        for n in 0..11 {
            held_take_profit(&mut h, n, 300 + n);
        }
        // ALT0 is merged twice; chunk 0 holds 300..309 and chunk 1 holds 310.
        let mut orders: Vec<_> = (0..11).map(full_stop).collect();
        orders.push(full_stop(0));
        place_orders(&mut h, orders);
        let first = h.take("cancel-tpsl");
        let rows: Vec<serde_json::Value> =
            serde_json::from_str(first.body.as_deref().unwrap()).unwrap();
        assert_eq!(rows.len(), 10);
        let acks: Vec<_> = rows
            .iter()
            .map(|row| serde_json::json!({"tpslId":row["tpslId"],"code":"0"}))
            .collect();
        h.respond(
            first,
            &serde_json::json!({"code":"0","data":acks}).to_string(),
        );
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"ALT10-USDT","tpslId":"310","side":"sell",{change},"marginMode":"cross","positionSide":"net","tpTriggerPrice":"66000"}}]}}"#
        ));
        resume_after(&mut h, 1000.0);
        let (cancels, placed) = answer_requests(&mut h);
        assert!(cancels.is_empty(), "ended {ended}");
        let mut expected: Vec<String> = (0..10).map(|n| format!("ALT{n}-USDT")).collect();
        expected.push("ALT0-USDT".into());
        assert_eq!(placed, expected, "ended {ended}");
        assert_eq!(
            h.e.store().order("310__take_profit").map(|o| o.status),
            Some(if ended {
                safe_cex_engine::model::OrderStatus::Canceled
            } else {
                safe_cex_engine::model::OrderStatus::Open
            })
        );
        assert_eq!(
            h.failures.last().unwrap().message,
            "BloFin protection changed before cancel; The orders for ALT10USDT were not sent. Check Open Orders.",
            "ended {ended}"
        );
        // The refused chunk's own row carries why it was not sent.
        let elements = h.failures.last().unwrap().elements.as_ref().unwrap();
        assert_eq!(
            elements
                .iter()
                .filter(|row| matches!(&row.result,
                    safe_cex_engine::write_plan::ElementResult::NotSent { error: Some(error) }
                        if error.message.starts_with("BloFin protection changed")))
                .count(),
            1,
            "{elements:?}"
        );
    }
}

/// A refused later chunk, or a refused placement, still lets every put-back whose chunk
/// BloFin acknowledged go; those needing the refused chunk are named (TEAL-868).
#[test]
fn a_refused_chunk_or_placement_still_sends_due_put_backs() {
    for refuse_chunk in [true, false] {
        let mut h = alt_markets(11);
        for n in 0..11 {
            held_take_profit(&mut h, n, 300 + n);
        }
        let mut orders: Vec<_> = (0..11).map(full_stop).collect();
        orders.push(full_stop(0));
        place_orders(&mut h, orders);
        let mut placed = Vec::new();
        let mut cancels = 0;
        for n in 0..40 {
            let Some(index) = h.pending.iter().position(|r| r.url.contains("tpsl")) else {
                let pause = h.actions.iter().rev().find_map(|a| match a {
                    Action::SetTimer { at_ms, .. } if *at_ms > h.now => Some(*at_ms - h.now),
                    _ => None,
                });
                match pause {
                    Some(pause) if pause <= 1000.0 => {
                        resume_after(&mut h, pause);
                        continue;
                    }
                    _ => break,
                }
            };
            let request = h.pending.remove(index);
            let body: serde_json::Value =
                serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
            if request.url.contains("cancel-tpsl") {
                cancels += 1;
                let rows: Vec<_> = body
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|row| serde_json::json!({"tpslId":row["tpslId"],"code":"0"}))
                    .collect();
                let reply = if refuse_chunk && cancels == 2 {
                    r#"{"code":"102015","msg":"cancel refused","data":null}"#.to_owned()
                } else {
                    serde_json::json!({"code":"0","data":rows}).to_string()
                };
                h.respond(request, &reply);
            } else {
                let symbol = body["instId"].as_str().unwrap().to_owned();
                let reply = if !refuse_chunk && symbol == "ALT10-USDT" {
                    r#"{"code":"102014","msg":"order refused","data":null}"#.to_owned()
                } else {
                    tpsl_placement_ack(&request, 900 + n)
                };
                placed.push(symbol);
                h.respond(request, &reply);
            }
        }
        assert_eq!(cancels, 2, "chunk refused {refuse_chunk}");
        let mut expected: Vec<String> = (0..10).map(|n| format!("ALT{n}-USDT")).collect();
        if !refuse_chunk {
            expected.push("ALT10-USDT".into());
        }
        expected.push("ALT0-USDT".into());
        assert_eq!(placed, expected, "chunk refused {refuse_chunk}");
        let message = &h.failures.last().unwrap().message;
        if refuse_chunk {
            assert!(message.contains("cancel refused"), "{message}");
            assert!(
                message.ends_with("The orders for ALT10USDT were not sent"),
                "{message}"
            );
        } else {
            assert!(message.contains("order refused"), "{message}");
            assert!(!message.contains("were not sent"), "{message}");
        }
    }
}

/// A put-back refused under envelope `0` after its cancel was acknowledged stays named as
/// gone and unprotected when a later refusal stops the command (TEAL-954).
#[test]
fn a_refused_put_back_stays_unprotected_when_a_later_refusal_ends_the_command() {
    for refuse_chunk in [false, true] {
        let mut h = alt_markets(11);
        for n in 0..11 {
            held_take_profit(&mut h, n, 300 + n);
        }
        place_orders(&mut h, (0..11).map(full_stop).collect());
        let mut cancels = 0;
        for n in 0..40 {
            let Some(index) = h.pending.iter().position(|r| r.url.contains("tpsl")) else {
                let pause = h.actions.iter().rev().find_map(|a| match a {
                    Action::SetTimer { at_ms, .. } if *at_ms > h.now => Some(*at_ms - h.now),
                    _ => None,
                });
                match pause {
                    Some(pause) if pause <= 1000.0 => {
                        resume_after(&mut h, pause);
                        continue;
                    }
                    _ => break,
                }
            };
            let request = h.pending.remove(index);
            let body: serde_json::Value =
                serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
            let reply = if request.url.contains("cancel-tpsl") {
                cancels += 1;
                let rows: Vec<_> = body
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|row| serde_json::json!({"tpslId":row["tpslId"],"code":"0"}))
                    .collect();
                if refuse_chunk && cancels == 2 {
                    r#"{"code":"102015","msg":"cancel refused","data":null}"#.to_owned()
                } else {
                    serde_json::json!({"code":"0","data":rows}).to_string()
                }
            } else {
                match body["instId"].as_str().unwrap() {
                    "ALT3-USDT" => REFUSED_TPSL_ROW.to_owned(),
                    "ALT10-USDT" if !refuse_chunk => ORDER_REFUSED.to_owned(),
                    _ => tpsl_placement_ack(&request, 900 + n),
                }
            };
            h.respond(request, &reply);
        }
        let error = h.failures.last().expect("the command fails");
        let message = &error.message;
        assert!(message.contains("ALT3USDT"), "{refuse_chunk}: {message}");
        assert_eq!(
            message
                .matches("Your ALT3USDT long position has no take profit")
                .count(),
            1,
            "{refuse_chunk}: {message}"
        );
        assert_eq!(
            error.protection,
            Some(safe_cex_engine::error::Protection::Unprotected),
            "{refuse_chunk}: {message}"
        );
    }
}

/// Answers cancels and placements in turn, firing their pauses, until `placements` have been
/// answered; the next pause is left unfired. Returns each placement's instId.
fn answer_placements(h: &mut Harness, placements: usize) -> Vec<String> {
    let mut placed = Vec::new();
    for n in 0..100 {
        if placed.len() == placements {
            break;
        }
        let Some(index) = h.pending.iter().position(|r| r.url.contains("tpsl")) else {
            let pause = h.actions.iter().rev().find_map(|a| match a {
                Action::SetTimer { at_ms, .. } if *at_ms > h.now => Some(*at_ms - h.now),
                _ => None,
            });
            match pause {
                Some(pause) if pause <= 1000.0 => {
                    resume_after(h, pause);
                    continue;
                }
                _ => break,
            }
        };
        let request = h.pending.remove(index);
        let body: serde_json::Value =
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        let reply = if request.url.contains("cancel-tpsl") {
            let rows: Vec<_> = body
                .as_array()
                .unwrap()
                .iter()
                .map(|row| serde_json::json!({"tpslId":row["tpslId"],"code":"0"}))
                .collect();
            serde_json::json!({"code":"0","data":rows})
        } else {
            placed.push(body["instId"].as_str().unwrap().to_owned());
            serde_json::json!({"code":"0","data":{"tpslId":(700 + n).to_string(),"clientOrderId":body["clientOrderId"],"code":"0"}})
        };
        h.respond(request, &reply.to_string());
    }
    placed
}
fn alt_change(alt: usize, id: usize, ended: bool) -> String {
    let state = if ended {
        r#""size":"-1","state":"canceled""#
    } else {
        r#""size":"3","state":"live""#
    };
    format!(
        r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"ALT{alt}-USDT","tpslId":"{id}","side":"sell",{state},"marginMode":"cross","positionSide":"net","tpTriggerPrice":"66000"}}]}}"#
    )
}

/// The release check refusing a later chunk still lets every placement needing no unsent
/// chunk go on the same Plan: ALT0's and ALT1's second merges reuse chunk 0, which BloFin
/// acknowledged (Codex r6 #1, CodeRabbit).
#[test]
fn a_veto_at_release_still_sends_the_placements_owed() {
    for ended in [false, true] {
        let mut h = alt_markets(11);
        for n in 0..11 {
            held_take_profit(&mut h, n, 300 + n);
        }
        let mut orders: Vec<_> = (0..11).map(full_stop).collect();
        orders.extend([full_stop(0), full_stop(1)]);
        place_orders(&mut h, orders);
        let mut placed = answer_placements(&mut h, 10);
        // Chunk 1 is issued once its pause ends; ALT10 changes before it is released.
        let (timer, at) = h
            .actions
            .iter()
            .rev()
            .find_map(|a| match a {
                Action::SetTimer { timer, at_ms } if *at_ms > h.now => Some((*timer, *at_ms)),
                _ => None,
            })
            .unwrap();
        h.handle(at, Event::TimerFired { timer });
        h.ws(&alt_change(10, 310, ended));
        let (cancels, rest) = answer_requests(&mut h);
        placed.extend(rest);
        assert!(cancels.is_empty(), "ended {ended}");
        assert_eq!(
            h.requests
                .iter()
                .filter(|(_, path)| path.contains("cancel-tpsl"))
                .count(),
            1
        );
        let mut expected: Vec<String> = (0..10).map(|n| format!("ALT{n}-USDT")).collect();
        expected.extend(["ALT0-USDT".into(), "ALT1-USDT".into()]);
        assert_eq!(placed, expected, "ended {ended}");
        let failure = h.failures.last().unwrap();
        assert_eq!(
            failure.message,
            "BloFin protection changed before cancel; The orders for ALT10USDT were not sent. Check Open Orders.",
            "ended {ended}"
        );
    }
}

/// An unproven owed put-back after a release veto takes the engine's after-refusal sentence,
/// as the engine's own terminal would, then the veto and the orders not sent (Claude r8).
#[test]
fn an_unproven_put_back_after_a_veto_keeps_the_after_refusal_words() {
    let mut h = alt_markets(11);
    for n in 0..11 {
        held_take_profit(&mut h, n, 300 + n);
    }
    let mut orders: Vec<_> = (0..11).map(full_stop).collect();
    orders.extend([full_stop(0), full_stop(1)]);
    place_orders(&mut h, orders);
    answer_placements(&mut h, 10);
    let (timer, at) = h
        .actions
        .iter()
        .rev()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms > h.now => Some((*timer, *at_ms)),
            _ => None,
        })
        .unwrap();
    h.handle(at, Event::TimerFired { timer });
    h.ws(&alt_change(10, 310, false));
    let (cancels, placed) = answer_scripted(&mut h, |_, _, inst| {
        (inst == "ALT1-USDT").then(|| (503, "Service Unavailable".to_owned()))
    });
    assert_eq!(
        (cancels, placed),
        (0, vec!["ALT0-USDT".to_owned(), "ALT1-USDT".to_owned()])
    );
    let failure = h.failures.last().unwrap();
    assert_eq!(failure.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert_eq!(
        failure.message,
        "This order change wasn’t confirmed because a later request didn’t complete; BloFin protection changed before cancel; The orders for ALT10USDT were not sent. Check your open orders before trying again."
    );
}

/// Claude r6's window: chunk 0 is acknowledged, chunk 1 is checked and issued, and ALT10's
/// leg changes before its release. ALT0's second merge, which reuses chunk 0, still goes.
#[test]
fn a_veto_at_release_still_sends_a_merge_of_an_acknowledged_chunk() {
    for ended in [false, true] {
        let mut h = alt_markets(11);
        for n in 0..11 {
            held_take_profit(&mut h, n, 300 + n);
        }
        let mut orders: Vec<_> = (0..11).map(full_stop).collect();
        orders.push(full_stop(0));
        place_orders(&mut h, orders);
        let mut placed = answer_placements(&mut h, 10);
        let (timer, at) = h
            .actions
            .iter()
            .rev()
            .find_map(|a| match a {
                Action::SetTimer { timer, at_ms } if *at_ms > h.now => Some((*timer, *at_ms)),
                _ => None,
            })
            .unwrap();
        h.handle(at, Event::TimerFired { timer });
        h.ws(&alt_change(10, 310, ended));
        let (cancels, rest) = answer_requests(&mut h);
        placed.extend(rest);
        assert!(cancels.is_empty(), "ended {ended}");
        let mut expected: Vec<String> = (0..10).map(|n| format!("ALT{n}-USDT")).collect();
        expected.push("ALT0-USDT".into());
        assert_eq!(placed, expected, "ended {ended}");
        assert_eq!(
            h.failures.last().unwrap().message,
            "BloFin protection changed before cancel; The orders for ALT10USDT were not sent. Check Open Orders.",
            "ended {ended}"
        );
    }
}

/// Envelope 0 acknowledges every row, as master's success path reads it, even one refused
/// at row level: ALT0's second merge is still owed when a later chunk is vetoed at release
/// (Codex r7 #1).
#[test]
fn an_envelope_zero_chunk_owes_even_a_row_refused_put_back() {
    let mut h = alt_markets(11);
    for n in 0..11 {
        held_take_profit(&mut h, n, 300 + n);
    }
    let mut orders: Vec<_> = (0..11).map(full_stop).collect();
    orders.push(full_stop(0));
    place_orders(&mut h, orders);
    let first = h.take("cancel-tpsl");
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(first.body.as_deref().unwrap()).unwrap();
    let answers: Vec<_> = rows
        .iter()
        .map(|row| {
            if row["tpslId"] == "300" {
                serde_json::json!({"tpslId":row["tpslId"],"code":"102015","msg":"cancel refused"})
            } else {
                serde_json::json!({"tpslId":row["tpslId"],"code":"0"})
            }
        })
        .collect();
    h.respond(
        first,
        &serde_json::json!({"code":"0","data":answers}).to_string(),
    );
    let mut placed = answer_placements(&mut h, 10);
    let (timer, at) = h
        .actions
        .iter()
        .rev()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms > h.now => Some((*timer, *at_ms)),
            _ => None,
        })
        .unwrap();
    h.handle(at, Event::TimerFired { timer });
    h.ws(&alt_change(10, 310, false));
    let (cancels, rest) = answer_requests(&mut h);
    placed.extend(rest);
    assert!(cancels.is_empty());
    let mut expected: Vec<String> = (0..10).map(|n| format!("ALT{n}-USDT")).collect();
    expected.push("ALT0-USDT".into());
    assert_eq!(placed, expected);
}

/// A command whose merges are all withheld still owes its independent orders: a refused
/// first stop lets the second go, and an unconfirmed one sends nothing more but names it
/// (Codex r7 #2).
#[test]
fn a_withheld_command_still_sends_or_names_its_independent_orders() {
    for unavailable in [false, true] {
        let mut h = alt_markets(12);
        for n in 1..10 {
            held_take_profit(&mut h, n, 300 + n);
        }
        held_take_profit(&mut h, 0, 390);
        held_take_profit(&mut h, 0, 391);
        let mut orders = vec![
            serde_json::json!({"symbol":"ALT0USDT","type":"stop_market","side":"sell","amount":2,"price":53000}),
            serde_json::json!({"symbol":"ALT11USDT","type":"stop_market","side":"sell","amount":2,"price":53000}),
        ];
        orders.extend((1..10).map(full_stop));
        orders.push(full_stop(0));
        place_orders(&mut h, orders);
        let first = h.take("order-tpsl");
        let body: serde_json::Value = serde_json::from_str(first.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["instId"], "ALT0-USDT");
        if unavailable {
            h.respond_status(first, 503, "Service Unavailable");
        } else {
            h.respond(
                first,
                r#"{"code":"102014","msg":"order refused","data":null}"#,
            );
        }
        let (cancels, placed) = answer_requests(&mut h);
        assert!(cancels.is_empty());
        let message = &h.failures.last().unwrap().message;
        assert!(
            message.contains("BloFin shows more than one whole-position TP/SL to merge"),
            "{message}"
        );
        if unavailable {
            assert!(placed.is_empty(), "{placed:?}");
            assert!(
                message.contains("The orders for ALT11USDT were not sent"),
                "{message}"
            );
        } else {
            assert_eq!(placed, ["ALT11-USDT"]);
            assert!(message.contains("order refused"), "{message}");
        }
    }
}

/// Answers cancels and placements in turn, firing pauses; `script` may replace the reply to
/// the n-th cancel or placement with a status and body. Returns the cancels and the
/// placements' instIds, in the order they were sent.
fn answer_scripted(
    h: &mut Harness,
    script: impl Fn(bool, usize, &str) -> Option<(u16, String)>,
) -> (usize, Vec<String>) {
    let mut cancels = 0;
    let mut placed = Vec::new();
    for n in 0..100 {
        let Some(index) = h.pending.iter().position(|r| r.url.contains("tpsl")) else {
            let pause = h.actions.iter().rev().find_map(|a| match a {
                Action::SetTimer { at_ms, .. } if *at_ms > h.now => Some(*at_ms - h.now),
                _ => None,
            });
            match pause {
                Some(pause) if pause <= 1000.0 => {
                    resume_after(h, pause);
                    continue;
                }
                _ => break,
            }
        };
        let request = h.pending.remove(index);
        let body: serde_json::Value =
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        let cancel = request.url.contains("cancel-tpsl");
        let (ordinal, inst) = if cancel {
            cancels += 1;
            (cancels, String::new())
        } else {
            let inst = body["instId"].as_str().unwrap().to_owned();
            placed.push(inst.clone());
            (placed.len(), inst)
        };
        let reply = script(cancel, ordinal, &inst).unwrap_or_else(|| {
            let data = if cancel {
                serde_json::json!(
                    body.as_array()
                        .unwrap()
                        .iter()
                        .map(|row| serde_json::json!({"tpslId":row["tpslId"],"code":"0"}))
                        .collect::<Vec<_>>()
                )
            } else {
                serde_json::json!({"tpslId":(800 + n).to_string(),"clientOrderId":body["clientOrderId"],"code":"0"})
            };
            (200, serde_json::json!({"code":"0","data":data}).to_string())
        });
        if reply.0 == 200 {
            h.respond(request, &reply.1);
        } else {
            h.respond_status(request, reply.0, &reply.1);
        }
    }
    (cancels, placed)
}
const CANCEL_REFUSED: &str = r#"{"code":"102015","msg":"cancel refused","data":null}"#;
const ORDER_REFUSED: &str = r#"{"code":"102014","msg":"order refused","data":null}"#;

/// A placement sent after the command stopped and then refused is named, with its own
/// refusal beside the first stop's (Claude r7): the independent ALT12 stop after a refused
/// first chunk, and ALT0's owed second merge after a refused second chunk.
#[test]
fn a_placement_refused_after_the_stop_is_named() {
    let mut h = alt_markets(13);
    for n in 0..11 {
        held_take_profit(&mut h, n, 300 + n);
    }
    let mut orders: Vec<_> = (0..11).map(full_stop).collect();
    orders.extend([full_stop(0), full_stop(1)]);
    orders.push(serde_json::json!({"symbol":"ALT12USDT","type":"stop_market","side":"sell","amount":2,"price":53000}));
    place_orders(&mut h, orders);
    let (cancels, placed) = answer_scripted(&mut h, |cancel, n, inst| {
        (cancel && n == 1 || inst == "ALT12-USDT").then(|| {
            let body = if cancel {
                CANCEL_REFUSED
            } else {
                ORDER_REFUSED
            };
            (200, body.to_owned())
        })
    });
    assert_eq!((cancels, placed), (1, vec!["ALT12-USDT".to_owned()]));
    let message = &h.failures.last().unwrap().message;
    assert!(message.contains("cancel refused"), "{message}");
    assert!(
        message.contains(
            "BloFin refused the orders for ALT12USDT: BloFin placement 102014: order refused"
        ),
        "{message}"
    );

    let mut h = alt_markets(11);
    for n in 0..11 {
        held_take_profit(&mut h, n, 300 + n);
    }
    let mut orders: Vec<_> = (0..11).map(full_stop).collect();
    orders.push(full_stop(0));
    place_orders(&mut h, orders);
    let (cancels, placed) = answer_scripted(&mut h, |cancel, n, _| {
        if cancel && n == 2 {
            Some((200, CANCEL_REFUSED.to_owned()))
        } else {
            (!cancel && n == 11).then(|| (200, ORDER_REFUSED.to_owned()))
        }
    });
    assert_eq!(cancels, 2);
    assert_eq!(placed.len(), 11);
    assert_eq!(placed[10], "ALT0-USDT");
    assert_eq!(
        h.failures.last().unwrap().message,
        "BloFin cancellation rejected: cancel refused; BloFin refused the orders for ALT0USDT: BloFin placement 102014: order refused; The orders for ALT10USDT were not sent"
    );
}

/// A placement sent after the stop whose outcome is unknown may have gone through: it is
/// never named as not sent.
#[test]
fn an_unknown_placement_after_the_stop_is_not_named_unsent() {
    let mut h = alt_markets(13);
    for n in 0..11 {
        held_take_profit(&mut h, n, 300 + n);
    }
    let mut orders: Vec<_> = (0..11).map(full_stop).collect();
    orders.push(serde_json::json!({"symbol":"ALT12USDT","type":"stop_market","side":"sell","amount":2,"price":53000}));
    place_orders(&mut h, orders);
    let (_, placed) = answer_scripted(&mut h, |cancel, n, inst| {
        if cancel && n == 1 {
            return Some((200, CANCEL_REFUSED.to_owned()));
        }
        (inst == "ALT12-USDT").then(|| {
            (
                200,
                r#"{"code":"599999","msg":"unlisted","data":null}"#.to_owned(),
            )
        })
    });
    assert_eq!(placed, ["ALT12-USDT"]);
    let failure = h.failures.last().unwrap();
    assert_eq!(failure.outcome, Some(safe_cex_engine::Outcome::Unknown));
    let symbols: Vec<String> = (0..11).map(|n| format!("ALT{n}USDT")).collect();
    assert_eq!(
        failure.message,
        format!(
            "We couldn’t confirm this change; BloFin cancellation rejected: cancel refused; The orders for {} were not sent. Check your open orders before trying again.",
            symbols.join(", ")
        )
    );
}

/// A withheld command whose independent stops are both refused names the second beside the
/// withheld merges, each part of the note on its own.
#[test]
fn a_withheld_command_names_an_independent_stop_refused_after_the_stop() {
    let mut h = alt_markets(12);
    for n in 1..10 {
        held_take_profit(&mut h, n, 300 + n);
    }
    held_take_profit(&mut h, 0, 390);
    held_take_profit(&mut h, 0, 391);
    let mut orders = vec![
        serde_json::json!({"symbol":"ALT0USDT","type":"stop_market","side":"sell","amount":2,"price":53000}),
        serde_json::json!({"symbol":"ALT11USDT","type":"stop_market","side":"sell","amount":2,"price":53000}),
    ];
    orders.extend((1..10).map(full_stop));
    orders.push(full_stop(0));
    place_orders(&mut h, orders);
    let (_, placed) = answer_scripted(&mut h, |_, _, _| Some((200, ORDER_REFUSED.to_owned())));
    assert_eq!(placed, ["ALT0-USDT", "ALT11-USDT"]);
    let symbols: Vec<String> = (1..10).chain([0]).map(|n| format!("ALT{n}USDT")).collect();
    assert_eq!(
        h.failures.last().unwrap().message,
        format!(
            "BloFin shows more than one whole-position TP/SL to merge, so the orders for {} were not sent; BloFin refused the orders for ALT0USDT, ALT11USDT: BloFin placement 102014: order refused",
            symbols.join(", ")
        )
    );
}

/// An unconfirmed placement after a refusal ends on the engine's own terminal, whose words
/// replace the venue's: it still names the orders not sent and any withheld merges, never
/// the unconfirmed one (Codex r8 #1).
#[test]
fn an_unconfirmed_placement_after_a_refusal_still_names_what_was_not_sent() {
    let mut h = alt_markets(3);
    held_take_profit(&mut h, 0, 300);
    place_orders(
        &mut h,
        vec![
            full_stop(0),
            serde_json::json!({"symbol":"ALT1USDT","type":"stop_market","side":"sell","amount":2,"price":53000}),
            serde_json::json!({"symbol":"ALT2USDT","type":"stop_market","side":"sell","amount":2,"price":53000}),
        ],
    );
    let (_, placed) = answer_scripted(&mut h, |cancel, _, inst| {
        if cancel {
            Some((200, CANCEL_REFUSED.to_owned()))
        } else {
            (inst == "ALT1-USDT").then(|| (503, "Service Unavailable".to_owned()))
        }
    });
    assert_eq!(placed, ["ALT1-USDT"]);
    let failure = h.failures.last().unwrap();
    assert_eq!(failure.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert!(
        failure
            .message
            .contains("The orders for ALT0USDT, ALT2USDT were not sent"),
        "{}",
        failure.message
    );

    let mut h = alt_markets(13);
    for n in 1..10 {
        held_take_profit(&mut h, n, 300 + n);
    }
    held_take_profit(&mut h, 0, 390);
    held_take_profit(&mut h, 0, 391);
    let sized = |n: usize| serde_json::json!({"symbol":format!("ALT{n}USDT"),"type":"stop_market","side":"sell","amount":2,"price":53000});
    let mut orders = vec![sized(0), sized(11), sized(12)];
    orders.extend((1..10).map(full_stop));
    orders.push(full_stop(0));
    place_orders(&mut h, orders);
    let (_, placed) = answer_scripted(&mut h, |_, n, _| match n {
        1 => Some((200, ORDER_REFUSED.to_owned())),
        2 => Some((503, "Service Unavailable".to_owned())),
        _ => None,
    });
    assert_eq!(placed, ["ALT0-USDT", "ALT11-USDT"]);
    let message = &h.failures.last().unwrap().message;
    assert!(
        message.contains("BloFin shows more than one whole-position TP/SL to merge"),
        "{message}"
    );
    assert!(
        message.contains("The orders for ALT12USDT were not sent"),
        "{message}"
    );
}

/// An unproven reply (HTTP 503) after an early stop ends on the engine's own terminal: the
/// words BloFin staged still say why it stopped and name every merge it dropped (Claude r8).
#[test]
fn an_unproven_reply_after_a_refused_chunk_names_the_dropped_merges() {
    let mut h = alt_markets(13);
    for n in 0..11 {
        held_take_profit(&mut h, n, 300 + n);
    }
    let mut orders: Vec<_> = (0..11).map(full_stop).collect();
    orders.extend([full_stop(0), full_stop(1)]);
    orders.push(serde_json::json!({"symbol":"ALT12USDT","type":"stop_market","side":"sell","amount":2,"price":53000}));
    place_orders(&mut h, orders);
    let (_, placed) = answer_scripted(&mut h, |cancel, n, inst| {
        if cancel && n == 1 {
            return Some((200, CANCEL_REFUSED.to_owned()));
        }
        (inst == "ALT12-USDT").then(|| (503, "Service Unavailable".to_owned()))
    });
    assert_eq!(placed, ["ALT12-USDT"]);
    let failure = h.failures.last().unwrap();
    assert_eq!(failure.outcome, Some(safe_cex_engine::Outcome::Unknown));
    let symbols: Vec<String> = (0..11).map(|n| format!("ALT{n}USDT")).collect();
    assert!(
        failure.message.contains("cancel refused"),
        "{}",
        failure.message
    );
    assert!(
        failure.message.contains(&format!(
            "The orders for {} were not sent",
            symbols.join(", ")
        )),
        "{}",
        failure.message
    );
    assert!(
        !failure.message.contains("ALT12USDT"),
        "{}",
        failure.message
    );
}

/// Words staged before the cancel name the queued put-back; an unproven reply to that
/// put-back itself must not name it as not sent (Claude r8).
#[test]
fn an_unproven_last_put_back_is_not_named_unsent() {
    let mut h = alt_markets(1);
    held_take_profit(&mut h, 0, 300);
    place_orders(&mut h, vec![full_stop(0)]);
    let (cancels, placed) = answer_scripted(&mut h, |cancel, _, _| {
        (!cancel).then(|| (503, "Service Unavailable".to_owned()))
    });
    assert_eq!((cancels, placed.len()), (1, 1));
    let failure = h.failures.last().unwrap();
    assert_eq!(failure.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert!(!failure.message.contains("not sent"), "{}", failure.message);
}

/// Chunk 0 answers envelope 0 with ALT0's row refused, then chunk 1 gets HTTP 503: ALT10's
/// merge and ALT0's second merge were never sent, and the engine's terminal names them
/// (Claude r8).
#[test]
fn an_unproven_later_chunk_after_a_row_refusal_names_the_unsent_merges() {
    let mut h = alt_markets(11);
    for n in 0..11 {
        held_take_profit(&mut h, n, 300 + n);
    }
    let mut orders: Vec<_> = (0..11).map(full_stop).collect();
    orders.push(full_stop(0));
    place_orders(&mut h, orders);
    let (cancels, placed) = answer_scripted(&mut h, |cancel, n, _| {
        if cancel && n == 1 {
            let rows: Vec<_> = (300..310)
                .map(|id| {
                    if id == 300 {
                        serde_json::json!({"tpslId":id.to_string(),"code":"102015","msg":"cancel refused"})
                    } else {
                        serde_json::json!({"tpslId":id.to_string(),"code":"0"})
                    }
                })
                .collect();
            return Some((200, serde_json::json!({"code":"0","data":rows}).to_string()));
        }
        (cancel && n == 2).then(|| (503, "Service Unavailable".to_owned()))
    });
    assert_eq!((cancels, placed.len()), (2, 10));
    let failure = h.failures.last().unwrap();
    assert_eq!(failure.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert!(
        failure
            .message
            .contains("The orders for ALT10USDT, ALT0USDT were not sent"),
        "{}",
        failure.message
    );
}

/// What the host does with a request's route preparation.
enum Prep {
    Ready,
    Fail,
    /// The host refuses the route with this error, as the native host refuses one over its
    /// request budget.
    Refuse(safe_cex_engine::VenueError),
    /// Ready, then this private-stream message lands before the call is released.
    ReadyAfter(String),
}

/// Like the harness's collect, but the host prepares each route as `prep` says.
fn collect_failing(
    h: &mut Harness,
    now: f64,
    prep: &mut dyn FnMut(&safe_cex_engine::HttpRequest) -> Prep,
) {
    use safe_cex_engine::request_context::{Claim, HttpAction, Prepared};
    h.now = now;
    h.e.prepare_dispatch(now);
    let mut out = Vec::new();
    loop {
        let actions: Vec<Action> = h.e.drain_actions().collect();
        if actions.is_empty() {
            break;
        }
        for action in actions {
            let Action::ManagedHttp(managed) = action else {
                out.push(action);
                continue;
            };
            match *managed {
                HttpAction::Prepare {
                    preparation,
                    request,
                    ..
                } => {
                    if !h.e.http_preparation_pending(preparation) {
                        continue;
                    }
                    let change = match prep(&request) {
                        Prep::Fail => {
                            h.e.http_preparation_failed(
                                now,
                                preparation,
                                safe_cex_engine::request_context::Error::TimedOut,
                                safe_cex_engine::VenueError::new("route unavailable"),
                            );
                            continue;
                        }
                        Prep::Refuse(error) => {
                            h.e.http_preparation_failed(
                                now,
                                preparation,
                                safe_cex_engine::request_context::Error::Invalid,
                                error,
                            );
                            continue;
                        }
                        Prep::Ready => None,
                        Prep::ReadyAfter(text) => Some(text),
                    };
                    h.e.http_prepared(
                        now,
                        preparation,
                        Prepared {
                            id: request.id.0,
                            expires_at: None,
                        },
                    );
                    if let Some(text) = change {
                        h.e.handle(
                            now,
                            Event::WsMessage {
                                socket: h.private,
                                text: &text,
                            },
                        );
                    }
                }
                HttpAction::Bind {
                    permit, request, ..
                } => {
                    if let Ok(Claim::Released(_)) = h.e.claim_http(now, permit) {
                        out.push(Action::Http(request));
                    }
                }
                HttpAction::Cancel { .. } => {}
                HttpAction::BindGroup { .. } => panic!("group"),
            }
        }
    }
    // A receipt with no request after it before the next receipt belongs to a request that
    // never reached the wire: it skips the harness's strict receipt check, but stays logged.
    let mut kept: Vec<Action> = Vec::with_capacity(out.len());
    let mut unsent = Vec::new();
    for action in out {
        let receipt = matches!(action, Action::Notice(Notice::CommandProgress { .. }));
        if receipt || matches!(action, Action::Http(_)) {
            let superseded = kept.iter().rposition(|a| {
                matches!(
                    a,
                    Action::Http(_) | Action::Notice(Notice::CommandProgress { .. })
                )
            });
            if let Some(i) = superseded.filter(|i| {
                receipt && matches!(kept[*i], Action::Notice(Notice::CommandProgress { .. }))
            }) {
                unsent.push(kept.remove(i));
            }
        }
        kept.push(action);
    }
    if let Some(i) = kept.iter().rposition(|a| {
        matches!(
            a,
            Action::Http(_) | Action::Notice(Notice::CommandProgress { .. })
        )
    }) && matches!(kept[i], Action::Notice(Notice::CommandProgress { .. }))
    {
        unsent.push(kept.remove(i));
    }
    h.collect_actions(kept);
    h.actions.extend(unsent);
}

/// The host fails to prepare the route of ALT0's owed second merge after chunk 1 is refused:
/// that placement never left, and it is named with its reason (Claude r8).
#[test]
fn a_placement_unprepared_after_the_stop_is_named() {
    let mut h = alt_markets(13);
    for n in 0..11 {
        held_take_profit(&mut h, n, 300 + n);
    }
    let mut orders: Vec<_> = (0..11).map(full_stop).collect();
    orders.extend([full_stop(0), full_stop(1)]);
    orders.push(serde_json::json!({"symbol":"ALT12USDT","type":"stop_market","side":"sell","amount":2,"price":53000}));
    place_orders(&mut h, orders);
    let mut cancels = 0;
    let mut placed: Vec<String> = vec![];
    let mut alt0 = 0;
    let mut fail = |r: &safe_cex_engine::HttpRequest| {
        if r.url.contains("order-tpsl")
            && r.body.as_deref().is_some_and(|b| b.contains("ALT0-USDT"))
        {
            alt0 += 1;
            if alt0 == 2 {
                return Prep::Fail;
            }
        }
        Prep::Ready
    };
    for n in 0..200 {
        let Some(index) = h.pending.iter().position(|r| r.url.contains("tpsl")) else {
            let pause = h
                .actions
                .iter()
                .filter_map(|a| match a {
                    Action::SetTimer { timer, at_ms } if *at_ms > h.now => Some((*timer, *at_ms)),
                    _ => None,
                })
                .min_by(|a, b| a.1.total_cmp(&b.1));
            match pause {
                Some((timer, at)) if at - h.now <= 1000.0 => {
                    h.handle(at, Event::TimerFired { timer });
                    collect_failing(&mut h, at, &mut fail);
                    continue;
                }
                _ => break,
            }
        };
        let request = h.pending.remove(index);
        let body: serde_json::Value =
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        let reply = if request.url.contains("cancel-tpsl") {
            cancels += 1;
            if cancels == 2 {
                CANCEL_REFUSED.to_owned()
            } else {
                let rows: Vec<_> = body
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|row| serde_json::json!({"tpslId":row["tpslId"],"code":"0"}))
                    .collect();
                serde_json::json!({"code":"0","data":rows}).to_string()
            }
        } else {
            placed.push(body["instId"].as_str().unwrap().to_owned());
            tpsl_placement_ack(&request, 800 + n)
        };
        let now = h.now.max(h.start);
        h.e.handle(
            now,
            Event::HttpResponse {
                request: request.id,
                response: safe_cex_engine::Response {
                    status: 200,
                    headers: "",
                    body: &reply,
                },
            },
        );
        collect_failing(&mut h, now, &mut fail);
    }
    assert_eq!(alt0, 2, "ALT0's second merge reached preparation");
    assert!(placed.contains(&"ALT12-USDT".to_owned()), "{placed:?}");
    let message = &h.failures.last().unwrap().message;
    assert!(
        message.contains("The orders for ALT0USDT were not sent: route unavailable"),
        "{message}"
    );
    assert!(
        message.contains("The orders for ALT10USDT were not sent"),
        "{message}"
    );
}

/// A fault the matrix injects into one request attempt.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    /// BloFin answers with a refusal.
    Refused,
    /// The host cannot prepare the route.
    Unprepared,
    /// Signing fails at release.
    Unsigned,
    /// A held leg the cancel puts back changes before release.
    Veto,
    /// HTTP 503: the engine seals the outcome Unknown.
    Unavailable,
    /// HTTP 200 with an unknown BloFin code: BloFin ends Unknown.
    InBand,
    /// A cancel batch answered envelope 2: its first rows refused, each with its own reason.
    RowsRefused(usize),
    /// A cancel batch answered envelope 2: its first row refused, its second Unknown.
    RowsMixed,
    /// The host refuses the route over its request budget (NotSent, RateLimited).
    Budget,
    /// The host refuses the route with this text, which a BloFin refusal may share.
    PrepRefused(&'static str),
}
impl Fault {
    fn cancel_only(self) -> bool {
        matches!(self, Fault::Veto | Fault::RowsRefused(_) | Fault::RowsMixed)
    }
    /// The row reasons a batch fault gives a chunk of `rows` legs, each required by name.
    fn row_reasons(self, rows: usize) -> Vec<String> {
        let refused = match self {
            Fault::RowsRefused(n) => n.min(rows),
            Fault::RowsMixed => 1,
            _ => 0,
        };
        (0..refused).map(|i| format!("row {i} refused")).collect()
    }
}

/// One request attempt of a matrix run: its kind, legs or symbol, fault, and whether it
/// reached the wire.
struct Attempt {
    cancel: bool,
    /// A cancel's leg count.
    rows: usize,
    symbol: Option<String>,
    fault: Option<Fault>,
    wire: bool,
}

/// Held legs and orders of each matrix layout; every order has its own symbol.
/// 0: Codex's pair, one chunk. 1: the pair with two independent stops. 2: two chunks and an
/// independent stop. 3: a split withheld beside independents. 4: Codex's in-band shape.
fn fault_layout(layout: usize) -> (Vec<(usize, usize)>, Vec<serde_json::Value>) {
    let sized = |n: usize| serde_json::json!({"symbol":format!("ALT{n}USDT"),"type":"stop_market","side":"sell","amount":2,"price":53000});
    match layout {
        0 => (vec![(0, 300), (1, 301)], vec![full_stop(0), full_stop(1)]),
        1 => (
            vec![(0, 300), (1, 301)],
            vec![full_stop(0), full_stop(1), sized(2), sized(3)],
        ),
        2 => (
            (0..11).map(|n| (n, 300 + n)).collect(),
            (0..11).map(full_stop).chain([sized(11)]).collect(),
        ),
        3 => (
            (1..10)
                .map(|n| (n, 300 + n))
                .chain([(0, 390), (0, 391)])
                .collect(),
            (1..10)
                .map(full_stop)
                .chain([full_stop(0), sized(10), sized(11)])
                .collect(),
        ),
        _ => (vec![(0, 300)], vec![full_stop(0), sized(1), sized(2)]),
    }
}

/// Runs one layout with `faults` at the given request attempts, answering every other
/// request with success.
/// A put-back refused before release, even over the request budget, leaves its held leg
/// cancelled: the ending names it gone and marks the position unprotected (TEAL-954).
#[test]
fn an_unreleased_put_back_marks_its_leg_gone_and_unprotected() {
    for fault in [
        Fault::Budget,
        Fault::Unprepared,
        Fault::PrepRefused("prepare refused"),
    ] {
        let (_, h) = run_faults(0, &[(1, fault)]);
        let error = h.failures.last().expect("the command fails");
        assert!(
            error.message.contains("has no take profit"),
            "{fault:?}: {}",
            error.message
        );
        assert_eq!(
            error.protection,
            Some(safe_cex_engine::error::Protection::Unprotected),
            "{fault:?}: {}",
            error.message
        );
    }
}

fn run_faults(layout: usize, faults: &[(usize, Fault)]) -> (Vec<Attempt>, Harness) {
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
    let armed = std::sync::Arc::new(AtomicBool::new(false));
    let gate = armed.clone();
    let draws = AtomicU8::new(0);
    let mut h = alt_markets_with(
        12,
        Some(Box::new(move |bytes: &mut [u8]| {
            if gate.swap(false, Ordering::SeqCst) {
                return Err("fixture entropy unavailable".into());
            }
            let draw = draws.fetch_add(1, Ordering::SeqCst);
            for (i, byte) in bytes.iter_mut().enumerate() {
                *byte = draw ^ (i as u8).wrapping_mul(29) ^ 0x5a;
            }
            Ok(())
        })),
    );
    let (held, orders) = fault_layout(layout);
    for (alt, id) in held {
        held_take_profit(&mut h, alt, id);
    }
    let attempts = std::rc::Rc::new(std::cell::RefCell::new(Vec::<Attempt>::new()));
    let by_request = std::rc::Rc::new(std::cell::RefCell::new(std::collections::HashMap::new()));
    let (seen, ids) = (attempts.clone(), by_request.clone());
    let mut prep = move |r: &safe_cex_engine::HttpRequest| {
        if !r.url.contains("cancel-tpsl") && !r.url.contains("order-tpsl") {
            return Prep::Ready;
        }
        let body: serde_json::Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
        let cancel = r.url.contains("cancel-tpsl");
        let mut seen = seen.borrow_mut();
        let index = seen.len();
        let fault = faults
            .iter()
            .find(|(at, _)| *at == index)
            .map(|(_, fault)| *fault)
            .filter(|fault| cancel || !fault.cancel_only());
        seen.push(Attempt {
            cancel,
            rows: if cancel {
                body.as_array().unwrap().len()
            } else {
                0
            },
            symbol: (!cancel).then(|| body["instId"].as_str().unwrap().replace('-', "")),
            fault,
            wire: false,
        });
        ids.borrow_mut().insert(r.id.0, index);
        match fault {
            Some(Fault::Unprepared) => Prep::Fail,
            Some(Fault::Budget) => Prep::Refuse(
                safe_cex_engine::VenueError::new("request budget refused")
                    .kind(safe_cex_engine::ErrorKind::RateLimited),
            ),
            Some(Fault::PrepRefused(text)) => Prep::Refuse(safe_cex_engine::VenueError::new(text)),
            Some(Fault::Unsigned) => {
                armed.store(true, Ordering::SeqCst);
                Prep::Ready
            }
            Some(Fault::Veto) => {
                let leg: usize = body[0]["tpslId"].as_str().unwrap().parse().unwrap();
                let alt = if leg >= 390 { 0 } else { leg - 300 };
                Prep::ReadyAfter(alt_change(alt, leg, false))
            }
            _ => Prep::Ready,
        }
    };
    h.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: serde_json::from_value(orders.into()).unwrap(),
        }),
    );
    collect_failing(&mut h, 1.0, &mut prep);
    for n in 0..200 {
        let Some(index) = h.pending.iter().position(|r| r.url.contains("tpsl")) else {
            let pause = h
                .actions
                .iter()
                .filter_map(|a| match a {
                    Action::SetTimer { timer, at_ms } if *at_ms > h.now => Some((*timer, *at_ms)),
                    _ => None,
                })
                .min_by(|a, b| a.1.total_cmp(&b.1));
            match pause {
                Some((timer, at)) if at - h.now <= 1000.0 => {
                    h.handle(at, Event::TimerFired { timer });
                    collect_failing(&mut h, at, &mut prep);
                    continue;
                }
                _ => break,
            }
        };
        let request = h.pending.remove(index);
        let body: serde_json::Value =
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        let attempt = by_request.borrow()[&request.id.0];
        let (cancel, fault) = {
            let mut attempts = attempts.borrow_mut();
            attempts[attempt].wire = true;
            (attempts[attempt].cancel, attempts[attempt].fault)
        };
        let batch = |refused: usize, unknown_row: bool| {
            let rows: Vec<_> = body
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(i, row)| match i {
                    _ if i < refused => serde_json::json!({"tpslId":row["tpslId"],"code":"102015","msg":format!("row {i} refused")}),
                    _ if i == refused && unknown_row => serde_json::json!({"tpslId":row["tpslId"],"code":"599999","msg":"system busy"}),
                    _ => serde_json::json!({"tpslId":row["tpslId"],"code":"0"}),
                })
                .collect();
            (
                200,
                serde_json::json!({"code":"2","msg":"partially succeeded","data":rows}).to_string(),
            )
        };
        let (status, reply) = match fault {
            None if cancel => {
                let rows: Vec<_> = body
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|row| serde_json::json!({"tpslId":row["tpslId"],"code":"0"}))
                    .collect();
                (200, serde_json::json!({"code":"0","data":rows}).to_string())
            }
            None => (200, tpsl_placement_ack(&request, 800 + n)),
            Some(Fault::Refused) if cancel => (200, CANCEL_REFUSED.to_owned()),
            Some(Fault::Refused) => (200, ORDER_REFUSED.to_owned()),
            Some(Fault::Unavailable) => (503, "Service Unavailable".to_owned()),
            Some(Fault::InBand) => (
                200,
                r#"{"code":"599999","msg":"system busy","data":null}"#.to_owned(),
            ),
            Some(Fault::RowsRefused(n)) => batch(n, false),
            Some(Fault::RowsMixed) => batch(1, true),
            Some(fault) => {
                panic!("layout {layout} {faults:?}: a {fault:?} attempt reached the wire")
            }
        };
        let now = h.now.max(h.start);
        h.e.handle(
            now,
            Event::HttpResponse {
                request: request.id,
                response: safe_cex_engine::Response {
                    status,
                    headers: "",
                    body: &reply,
                },
            },
        );
        collect_failing(&mut h, now, &mut prep);
    }
    drop(prep);
    let attempts = std::rc::Rc::try_unwrap(attempts)
        .ok()
        .expect("the run is over")
        .into_inner();
    (attempts, h)
}

/// The symbols a terminal names as failed: refused by BloFin, or not sent with a reason.
/// The bare "were not sent." of an order never attempted is not a failure.
fn named_as_failed(message: &str) -> std::collections::BTreeSet<String> {
    let mut named = std::collections::BTreeSet::new();
    let mut add = |list: &str| named.extend(list.split(", ").map(str::to_owned));
    for (at, lead) in message.match_indices("BloFin refused the orders for ") {
        let rest = &message[at + lead.len()..];
        add(&rest[..rest.find(':').expect("a reason")]);
    }
    for (at, lead) in message.match_indices("The orders for ") {
        let rest = &message[at + lead.len()..];
        if let Some(end) = rest.find(" were not sent")
            && rest[end + " were not sent".len()..].starts_with(':')
        {
            add(&rest[..end]);
        }
    }
    named
}

/// The symbols of the terminal journal's definite refusals, by each row's caller identity.
fn journal_failed(h: &Harness) -> std::collections::BTreeSet<String> {
    let symbols: std::collections::HashMap<String, String> = h
        .actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(Notice::CommandProgress { receipts, .. }) => Some(receipts),
            _ => None,
        })
        .flatten()
        .map(|receipt| (receipt.identity.clone(), receipt.symbol.clone()))
        .collect();
    let failure = h.failures.last().expect("a terminal");
    failure
        .elements
        .as_ref()
        .expect("the journal survives the terminal")
        .iter()
        .filter(|row| {
            matches!(
                row.result,
                safe_cex_engine::write_plan::ElementResult::NotSent { error: Some(_) }
            )
        })
        .filter_map(|row| row.element.client_order_id.as_ref())
        .filter_map(|identity| symbols.get(identity).cloned())
        .collect()
}

/// What the terminal names as failed is exactly what its journal settled refused (Codex r11).
fn assert_named_failures_match_the_journal(h: &Harness) {
    let message = &h.failures.last().expect("a terminal").message;
    assert_eq!(named_as_failed(message), journal_failed(h), "{message}");
}

/// The one terminal a faulted run ends on names every order that was not placed and never
/// one whose outcome is Unknown or that BloFin accepted, and carries each definite
/// failure's reason, first stop included.
fn check_terminal(layout: usize, faults: &[(usize, Fault)], attempts: &[Attempt], h: &Harness) {
    let label = format!("layout {layout} faults {faults:?}");
    assert_eq!(h.failures.len(), 1, "{label}");
    let message = &h.failures[0].message;
    assert_eq!(
        named_as_failed(message),
        journal_failed(h),
        "{label}: {message}"
    );
    for order in fault_layout(layout).1 {
        let symbol = order["symbol"].as_str().unwrap();
        let settled = attempts.iter().any(|attempt| {
            attempt.symbol.as_deref() == Some(symbol)
                && attempt.wire
                && matches!(
                    attempt.fault,
                    None | Some(Fault::Unavailable | Fault::InBand)
                )
        });
        assert_eq!(
            message.contains(symbol),
            !settled,
            "{label}: {symbol} in {message}"
        );
    }
    for attempt in attempts {
        for reason in attempt
            .fault
            .map_or(vec![], |fault| fault.row_reasons(attempt.rows))
        {
            assert!(message.contains(&reason), "{label}: {reason} in {message}");
        }
        let reason = match (attempt.fault, attempt.cancel) {
            (Some(Fault::Refused), true) => "cancel refused",
            (Some(Fault::Refused), false) => "order refused",
            (Some(Fault::Unprepared), _) => "route unavailable",
            (Some(Fault::Budget), _) => "request budget refused",
            (Some(Fault::Unsigned), _) => "Signing provider is unavailable",
            (Some(Fault::Veto), _) => "BloFin protection changed before cancel",
            _ => continue,
        };
        assert!(message.contains(reason), "{label}: {reason} in {message}");
    }
}

/// Every terminal names each failed and unsent order with its reason, whatever fails and
/// wherever (Codex r9): each request attempt of five layouts meets each fault, and every
/// definite fault is followed by each fault at later attempts. This replaces chasing shapes.
/// Partial cancel batches carry a distinct reason per refused row, each required (Codex r10).
#[test]
fn every_terminal_names_each_failed_and_unsent_order() {
    use Fault::*;
    for layout in 0..5 {
        let (clean, h) = run_faults(layout, &[]);
        // Layout 3 withholds its split merges, so even its clean run ends on a terminal.
        if layout == 3 {
            check_terminal(layout, &[], &clean, &h);
        } else {
            assert!(h.failures.is_empty(), "layout {layout}: {:?}", h.failures);
        }
        assert!(clean.iter().all(|attempt| attempt.wire));
        for first in 0..clean.len() {
            for kind in [
                Refused,
                Unprepared,
                Unsigned,
                Budget,
                Veto,
                Unavailable,
                InBand,
                RowsRefused(2),
                RowsRefused(3),
                RowsMixed,
            ] {
                if kind.cancel_only() && !clean[first].cancel {
                    continue;
                }
                let faults = [(first, kind)];
                let (attempts, h) = run_faults(layout, &faults);
                check_terminal(layout, &faults, &attempts, &h);
                if matches!(kind, Unavailable | InBand | RowsMixed) {
                    continue;
                }
                // The two big layouts take the next attempt only; the rest every later one.
                let last = if matches!(layout, 2 | 3) {
                    first + 1
                } else {
                    clean.len() - 1
                };
                for second in first + 1..=last {
                    for then in [Refused, Unprepared, Unsigned, Budget, Unavailable, InBand] {
                        let faults = [(first, kind), (second, then)];
                        let (attempts, h) = run_faults(layout, &faults);
                        check_terminal(layout, &faults, &attempts, &h);
                    }
                }
            }
        }
    }
}

/// Codex r9 #1: the first placement failing before the wire or at BloFin is named with its
/// reason, and the reversed route names the other symbol instead.
#[test]
fn a_failed_first_placement_is_named_and_its_reverse_differs() {
    for kind in [Fault::Unprepared, Fault::Refused, Fault::Unsigned] {
        let words: Vec<String> = [(1, "ALT0USDT", "ALT1USDT"), (2, "ALT1USDT", "ALT0USDT")]
            .into_iter()
            .map(|(at, failed, placed)| {
                let (attempts, h) = run_faults(0, &[(at, kind)]);
                assert_eq!(attempts[at].symbol.as_deref(), Some(failed));
                let message = h.failures.last().unwrap().message.clone();
                assert!(message.contains(failed), "{kind:?}: {message}");
                assert!(!message.contains(placed), "{kind:?}: {message}");
                message
            })
            .collect();
        assert_ne!(words[0], words[1], "{kind:?}");
    }
}

/// Codex r9 #2: a refused cancel, then an in-band Unknown on the independent ALT1 with ALT2
/// still queued, keeps the first reason and names ALT0 and ALT2, as the HTTP 503 control does.
#[test]
fn an_in_band_unknown_keeps_the_first_reason() {
    for then in [Fault::InBand, Fault::Unavailable] {
        let (attempts, h) = run_faults(4, &[(0, Fault::Refused), (1, then)]);
        assert_eq!(attempts[1].symbol.as_deref(), Some("ALT1USDT"));
        let failure = h.failures.last().unwrap();
        assert_eq!(failure.outcome, Some(safe_cex_engine::Outcome::Unknown));
        for part in ["cancel refused", "ALT0USDT", "ALT2USDT"] {
            assert!(
                failure.message.contains(part),
                "{then:?}: {}",
                failure.message
            );
        }
        assert!(
            !failure.message.contains("ALT1USDT"),
            "{then:?}: {}",
            failure.message
        );
    }
}

/// A refused placement batch keeps each row's own reason on the terminal (Codex r10): two
/// limit orders on ALT1 answered envelope 1 with distinct reasons, ahead of ALT0's merge.
#[test]
fn a_refused_placement_batch_keeps_each_row_reason() {
    let mut h = alt_markets(2);
    held_take_profit(&mut h, 0, 300);
    let limit = serde_json::json!({"symbol":"ALT1USDT","type":"limit","side":"buy","amount":1,"price":50000});
    place_orders(&mut h, vec![full_stop(0), limit.clone(), limit]);
    h.reply_batch(r#"{"code":"1","msg":"all failed","data":[{"orderId":"","code":"102014","msg":"first reason"},{"orderId":"","code":"102014","msg":"second reason"}]}"#,
    );
    assert!(h.pending.is_empty());
    assert_eq!(
        h.failures.last().unwrap().message,
        "BloFin refused the orders for ALT1USDT: first reason; BloFin refused the orders for ALT1USDT: second reason; The orders for ALT0USDT were not sent"
    );

    // A refused row beside an Unknown one: only the refusal is named.
    let mut h = alt_markets(2);
    held_take_profit(&mut h, 0, 300);
    let limit = serde_json::json!({"symbol":"ALT1USDT","type":"limit","side":"buy","amount":1,"price":50000});
    place_orders(&mut h, vec![full_stop(0), limit.clone(), limit]);
    h.reply_batch(r#"{"code":"1","msg":"all failed","data":[{"orderId":"","code":"102014","msg":"first reason"},{"orderId":"","code":"599999","msg":"system busy"}]}"#,
    );
    let failure = h.failures.last().unwrap();
    assert_eq!(failure.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert!(
        failure
            .message
            .contains("BloFin refused the orders for ALT1USDT: first reason"),
        "{}",
        failure.message
    );
    assert_named_failures_match_the_journal(&h);
    assert!(
        !failure.message.contains("system busy"),
        "{}",
        failure.message
    );

    // A batch whose route the host cannot prepare never left: its rows are named not sent.
    let mut h = alt_markets(2);
    held_take_profit(&mut h, 0, 300);
    let limit = serde_json::json!({"symbol":"ALT1USDT","type":"limit","side":"buy","amount":1,"price":50000});
    h.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: serde_json::from_value(vec![full_stop(0), limit.clone(), limit].into())
                .unwrap(),
        }),
    );
    collect_failing(&mut h, 1.0, &mut |r: &safe_cex_engine::HttpRequest| {
        if r.url.contains("batch-orders") {
            Prep::Fail
        } else {
            Prep::Ready
        }
    });
    assert!(h.pending.is_empty());
    let message = &h.failures.last().unwrap().message;
    assert!(
        message.contains("The orders for ALT1USDT were not sent: route unavailable"),
        "{message}"
    );
    assert!(!message.contains("BloFin refused"), "{message}");
    assert_named_failures_match_the_journal(&h);
}

/// A refused batch row whose caller identity is duplicated, unrelated or missing is Unknown
/// in the journal, so it is never named refused; nor is the accepted row (Codex r11 #1).
#[test]
fn an_unaligned_refused_row_is_never_named_refused() {
    for variant in ["duplicate", "unrelated", "missing"] {
        let mut h = alt_markets(2);
        held_take_profit(&mut h, 0, 300);
        let limit = serde_json::json!({"symbol":"ALT1USDT","type":"limit","side":"buy","amount":1,"price":50000});
        place_orders(&mut h, vec![full_stop(0), limit.clone(), limit]);
        let batch = h.take("batch-orders");
        let body: serde_json::Value = serde_json::from_str(batch.body.as_deref().unwrap()).unwrap();
        let first = body[0]["clientOrderId"].as_str().unwrap();
        let identity = match variant {
            "duplicate" => first,
            "unrelated" => "ts0000000000000000000000000000ff",
            _ => "",
        };
        let reply = serde_json::json!({"code":"2","msg":"partially succeeded","data":[
            {"orderId":"901","clientOrderId":first,"code":"0","msg":"success"},
            {"orderId":"","clientOrderId":identity,"code":"102014","msg":"refused"},
        ]});
        h.respond(batch, &reply.to_string());
        let message = &h.failures.last().expect(variant).message;
        assert!(
            !message.contains("refused the orders for ALT1USDT"),
            "{variant}: {message}"
        );
        assert_named_failures_match_the_journal(&h);
    }
}

/// A placement row BloFin accepted (code 0, an order ID) is never named refused, whatever
/// its text; the "success" control goes on to ALT0's merge (Codex r11 #2).
#[test]
fn an_accepted_placement_is_never_named_refused() {
    for msg in ["", "Order placed successfully", "success"] {
        let mut h = alt_markets(2);
        held_take_profit(&mut h, 0, 300);
        let limit = serde_json::json!({"symbol":"ALT1USDT","type":"limit","side":"buy","amount":1,"price":50000});
        place_orders(&mut h, vec![full_stop(0), limit]);
        h.reply_batch(
            &serde_json::json!({"code":"0","data":[{"orderId":"999","code":"0","msg":msg}]})
                .to_string(),
        );
        if msg == "success" {
            assert!(h.failures.is_empty(), "{:?}", h.failures);
            continue;
        }
        let message = &h.failures.last().expect(msg).message;
        assert!(
            !message.contains("refused the orders for ALT1USDT"),
            "{msg:?}: {message}"
        );
        assert_named_failures_match_the_journal(&h);
    }
}

/// A refusal BloFin gives and a route refused before release that share their text stay
/// apart, in either order: the sent one reads refused, the other not sent (Codex r12).
#[test]
fn a_shared_reason_keeps_refused_and_unsent_apart() {
    const SHARED: &str = "BloFin placement 102014: order refused";
    for (refused, unsent, faults) in [
        (
            "ALT2USDT",
            "ALT3USDT",
            [(3, Fault::Refused), (4, Fault::PrepRefused(SHARED))],
        ),
        (
            "ALT3USDT",
            "ALT2USDT",
            [(3, Fault::PrepRefused(SHARED)), (4, Fault::Refused)],
        ),
    ] {
        let (attempts, h) = run_faults(1, &faults);
        assert_eq!(attempts[3].symbol.as_deref(), Some("ALT2USDT"));
        let message = &h.failures.last().unwrap().message;
        assert!(
            message.contains(&format!(
                "BloFin refused the orders for {refused}: {SHARED}"
            )),
            "{message}"
        );
        assert!(
            message.contains(&format!("The orders for {unsent} were not sent: {SHARED}")),
            "{message}"
        );
        assert_named_failures_match_the_journal(&h);
    }
}

/// Every refusal reaches its terminal with a reason (Codex r12 #2, r13): whatever BloFin's
/// text (missing, empty, spaces, stops only, or real) and wherever it enters (a placement
/// row or whole call, a partial cancel's row or whole call, an accepted row whose text is
/// no success, an envelope contradicting accepted cancel rows), the reason is BloFin's
/// text without its trailing stops, or "code N" exactly when nothing else is left.
#[test]
fn every_refusal_reason_is_its_text_or_its_code() {
    let texts = [
        None,
        Some(""),
        Some(" "),
        Some("."),
        Some("..."),
        Some(" . "),
        Some("ok text"),
        // Native text that reads like the engine's own guidance sentence (Codex r14).
        Some("Check your leverage before trying again!"),
    ];
    for msg in texts {
        let with = |mut row: serde_json::Value| {
            if let Some(msg) = msg {
                row["msg"] = serde_json::json!(msg);
            }
            row
        };
        let text = msg.map_or("", |msg| msg.trim().trim_end_matches(['.', '!', ' ']));
        let empty = text.is_empty();
        let check = |h: &Harness, code: &str, shape: &str| {
            let message = &h.failures.last().expect(shape).message;
            let label = format!("{shape} {msg:?}: {message}");
            let fallback = format!("code {code}");
            assert_eq!(message.contains(&fallback), empty, "{label}");
            assert!(empty || message.contains(text), "{label}");
            for part in message.split("; ") {
                let part = part.trim().trim_end_matches('.');
                assert!(!part.is_empty() && !part.ends_with(':'), "{label}");
            }
            assert_named_failures_match_the_journal(h);
        };

        // A placement row.
        let mut h = alt_markets(2);
        held_take_profit(&mut h, 0, 300);
        let limit = serde_json::json!({"symbol":"ALT1USDT","type":"limit","side":"buy","amount":1,"price":50000});
        place_orders(&mut h, vec![full_stop(0), limit]);
        let row = with(serde_json::json!({"orderId":"","code":"102014"}));
        h.reply_batch(&serde_json::json!({"code":"1","msg":"all failed","data":[row]}).to_string());
        check(&h, "102014", "placement row");

        // A partial cancel's row: ALT1's put-back still goes.
        let mut h = alt_markets(2);
        held_take_profit(&mut h, 0, 300);
        held_take_profit(&mut h, 1, 301);
        place_orders(&mut h, vec![full_stop(0), full_stop(1)]);
        let rows = [
            with(serde_json::json!({"tpslId":"300","code":"102015"})),
            serde_json::json!({"tpslId":"301","code":"0"}),
        ];
        h.reply(
            "cancel-tpsl",
            &serde_json::json!({"code":"2","msg":"partially succeeded","data":rows}).to_string(),
        );
        let (_, placed) = answer_scripted(&mut h, |_, _, _| None);
        assert_eq!(placed, ["ALT1-USDT"]);
        check(&h, "102015", "partial cancel row");

        // The same row, then HTTP 503 on ALT1's put-back: the reason survives the Unknown
        // terminal's composition (Codex r14).
        let mut h = alt_markets(2);
        held_take_profit(&mut h, 0, 300);
        held_take_profit(&mut h, 1, 301);
        place_orders(&mut h, vec![full_stop(0), full_stop(1)]);
        h.reply(
            "cancel-tpsl",
            &serde_json::json!({"code":"2","msg":"partially succeeded","data":rows}).to_string(),
        );
        let (_, placed) = answer_scripted(&mut h, |_, _, _| {
            Some((503, "Service Unavailable".to_owned()))
        });
        assert_eq!(placed, ["ALT1-USDT"]);
        assert_eq!(
            h.failures.last().unwrap().outcome,
            Some(safe_cex_engine::Outcome::Unknown)
        );
        check(&h, "102015", "partial cancel row, then 503");

        // A whole-call cancel refusal: the independent ALT1 stop still goes.
        let mut h = alt_markets(2);
        held_take_profit(&mut h, 0, 300);
        place_orders(
            &mut h,
            vec![
                full_stop(0),
                serde_json::json!({"symbol":"ALT1USDT","type":"stop_market","side":"sell","amount":2,"price":53000}),
            ],
        );
        let reply = with(serde_json::json!({"code":"102015","data":null}));
        h.reply("cancel-tpsl", &reply.to_string());
        let (_, placed) = answer_scripted(&mut h, |_, _, _| None);
        assert_eq!(placed, ["ALT1-USDT"]);
        check(&h, "102015", "whole-call cancel refusal");

        // A whole-call placement refusal: the independent ALT1 stop, after ALT0's merge.
        let mut h = alt_markets(2);
        held_take_profit(&mut h, 0, 300);
        place_orders(
            &mut h,
            vec![
                full_stop(0),
                serde_json::json!({"symbol":"ALT1USDT","type":"stop_market","side":"sell","amount":2,"price":53000}),
            ],
        );
        let reply = with(serde_json::json!({"code":"102014","data":null})).to_string();
        let (_, placed) = answer_scripted(&mut h, |_, _, inst| {
            (inst == "ALT1-USDT").then(|| (200, reply.clone()))
        });
        assert_eq!(placed, ["ALT0-USDT", "ALT1-USDT"]);
        check(&h, "102014", "whole-call placement refusal");

        // An accepted row whose text is no success: master's dispatch policy fails the call,
        // and the row stays placed. A row with no text is a success.
        let mut h = alt_markets(2);
        held_take_profit(&mut h, 0, 300);
        let limit = serde_json::json!({"symbol":"ALT1USDT","type":"limit","side":"buy","amount":1,"price":50000});
        place_orders(&mut h, vec![full_stop(0), limit]);
        let row = with(serde_json::json!({"orderId":"999","code":"0"}));
        h.reply_batch(&serde_json::json!({"code":"0","data":[row]}).to_string());
        if msg.is_some() {
            check(&h, "0", "accepted row");
        } else {
            assert!(h.failures.is_empty(), "{:?}", h.failures);
        }

        // An envelope contradicting cancel rows that all read accepted: both put-backs go.
        let mut h = alt_markets(2);
        held_take_profit(&mut h, 0, 300);
        held_take_profit(&mut h, 1, 301);
        place_orders(&mut h, vec![full_stop(0), full_stop(1)]);
        let reply = with(serde_json::json!({"code":"2","data":[
            {"tpslId":"300","code":"0"},
            {"tpslId":"301","code":"0"},
        ]}));
        h.reply("cancel-tpsl", &reply.to_string());
        let (_, placed) = answer_scripted(&mut h, |_, _, _| None);
        assert_eq!(placed, ["ALT0-USDT", "ALT1-USDT"]);
        check(&h, "2", "contradicted cancel envelope");

        // Amend, setting and HTTP-status refusals (TEAL-917): the reason is exact, as these
        // messages name the code beside it.
        let reason = |code: &str| {
            if empty {
                format!("code {code}")
            } else {
                text.to_owned()
            }
        };
        let envelope = with(serde_json::json!({"code":"102014","data":null})).to_string();
        let row = with(serde_json::json!({"orderId":"12","tpslId":"91","code":"102014"}));
        let row = serde_json::json!({"code":"0","msg":"success","data":[row]}).to_string();
        let refused = Some(safe_cex_engine::Outcome::Rejected);

        for reply in [&envelope, &row] {
            let mut h = limit_edit();
            h.reply("amend-order", reply);
            let error = h.failures.last().expect("a refused edit");
            assert_eq!(
                error.message,
                format!(
                    "Your BTCUSDT limit order is unchanged: BloFin refused the edit (102014: {})",
                    reason("102014")
                )
            );
            assert_eq!(error.outcome, refused);

            // A refused TP/SL amend falls back to a cancel; refusing that ends the command,
            // whose journal keeps the amend's own refusal.
            let mut h = combined_leg_cancel();
            h.reply("amend-tpsl", reply);
            h.reply("cancel-tpsl", CANCEL_REFUSED);
            let error = h.failures.last().expect("a refused cancel");
            let expected = format!("BloFin TP/SL amend 102014: {}", reason("102014"));
            assert!(
                error.elements.as_ref().unwrap().iter().any(|row| matches!(
                    &row.result,
                    safe_cex_engine::write_plan::ElementResult::NotSent { error: Some(error) }
                        if error.message == expected
                )),
                "{expected}: {error:?}"
            );

            let mut h = leverage_change();
            h.reply("set-leverage", reply);
            let error = h.failures.last().expect("a refused setting");
            assert_eq!(
                error.message,
                format!(
                    "BloFin leverage setting rejected (HTTP 200, venue code 102014): {}",
                    reason("102014")
                )
            );
            assert_eq!(error.outcome, refused);
        }

        // HTTP 403: BloFin's envelope, and a plain or empty body.
        let plain = msg.unwrap_or_default().to_owned();
        for (body, code) in [(&envelope, "102014"), (&plain, "403")] {
            let mut h = limit_edit();
            let request = h.take("amend-order");
            h.respond_status(request, 403, body);
            let error = h.failures.last().expect("a refused edit");
            assert_eq!(
                error.message,
                format!("BloFin HTTP 403: {}", reason(code)),
                "{body}"
            );
            assert_eq!(error.outcome, refused, "{body}");
        }
    }
}

/// A price edit of a resting limit, its amend waiting for BloFin's answer.
fn limit_edit() -> Harness {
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
            amount: None,
        }),
    );
    h.collect();
    h
}

/// One leg of a combined TP/SL cancelled, its amend waiting for BloFin's answer.
fn combined_leg_cancel() -> Harness {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(COMBINED_TPSL_91);
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["91__take_profit".into()],
        }),
    );
    h.collect();
    h
}

/// A leverage change waiting for BloFin's answer.
fn leverage_change() -> Harness {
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
    h
}

/// A host refusal before release names its order with a reason even when its text is
/// empty or only stops: a cancel and a placement (Codex r14).
#[test]
fn an_unreleased_refusal_always_has_a_reason() {
    for text in ["", " ", ".", "...", "route busy."] {
        for (at, shape) in [(0, "cancel"), (3, "placement")] {
            let faults = [(at, Fault::PrepRefused(text))];
            let (attempts, h) = run_faults(1, &faults);
            check_terminal(1, &faults, &attempts, &h);
            let message = &h.failures.last().unwrap().message;
            let label = format!("{shape} {text:?}: {message}");
            let blank = text.trim().trim_matches('.').is_empty();
            assert_eq!(message.contains("no reason given"), blank, "{label}");
            assert!(blank || message.contains("route busy"), "{label}");
            for part in message.split("; ") {
                let part = part.trim().trim_end_matches('.');
                assert!(!part.is_empty() && !part.ends_with(':'), "{label}");
            }
        }
    }
}

/// A command refused at Plan admission (here a full request queue) sends nothing and names
/// the withheld merges and every independent order (Codex r8 #2).
#[test]
fn a_command_refused_at_admission_names_its_withheld_and_unsent_orders() {
    for queued in [127, 128] {
        let mut h = alt_markets(12);
        for n in 1..10 {
            held_take_profit(&mut h, n, 300 + n);
        }
        held_take_profit(&mut h, 0, 390);
        held_take_profit(&mut h, 0, 391);
        for n in 0..queued {
            h.handle(
                1.0,
                Event::Command(Command::Query {
                    command: 1000 + n,
                    query: safe_cex_engine::Query::Income {
                        symbol: None,
                        kind: None,
                        from_ms: None,
                        to_ms: None,
                        limit: None,
                    },
                }),
            );
        }
        h.collect();
        let sized = |n: usize| serde_json::json!({"symbol":format!("ALT{n}USDT"),"type":"stop_market","side":"sell","amount":2,"price":53000});
        let mut orders: Vec<_> = (1..10).map(full_stop).collect();
        orders.push(full_stop(0));
        orders.extend([sized(10), sized(11)]);
        place_orders(&mut h, orders);
        let sent = h.pending.iter().any(|r| r.url.contains("order-tpsl"));
        if queued == 127 {
            assert!(sent, "the control admits the first stop");
            continue;
        }
        assert!(!sent);
        let failure = h.failures.last().unwrap();
        assert_eq!(failure.outcome, Some(safe_cex_engine::Outcome::NotSent));
        assert!(
            failure
                .message
                .contains("BloFin shows more than one whole-position TP/SL to merge"),
            "{}",
            failure.message
        );
        assert!(
            failure
                .message
                .contains("The orders for ALT10USDT, ALT11USDT were not sent"),
            "{}",
            failure.message
        );
    }
}

/// A placement after the stop that fails before release (its signature) is named with its
/// reason (Codex r8 #3).
#[test]
fn a_placement_unsigned_after_the_stop_is_named() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let refuse = Arc::new(AtomicBool::new(false));
    let gate = refuse.clone();
    let mut h = Harness::with_signing_entropy(Box::new(move |bytes| {
        if gate.load(Ordering::SeqCst) {
            return Err("fixture entropy unavailable".into());
        }
        bytes.fill(7);
        Ok(())
    }));
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"66000","state":"live"}]}"#);
    let orders = serde_json::from_str(
        r#"[{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":55000},{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":2,"price":53000}]"#,
    )
    .unwrap();
    h.handle(
        1.0,
        Event::Command(Command::PlaceOrders { command: 7, orders }),
    );
    h.collect();
    let gate = refuse.clone();
    let (cancels, placed) = answer_scripted(&mut h, move |cancel, _, _| {
        (!cancel).then(|| {
            gate.store(true, Ordering::SeqCst);
            (200, ORDER_REFUSED.to_owned())
        })
    });
    assert_eq!((cancels, placed.len()), (1, 1));
    let message = &h.failures.last().unwrap().message;
    assert!(message.contains("order refused"), "{message}");
    assert!(
        message.contains("The orders for BTCUSDT were not sent"),
        "{message}"
    );
    assert!(
        message.contains("Signing provider is unavailable"),
        "{message}"
    );
}

/// An unconfirmed later chunk (HTTP 503) ends on the engine's own terminal, which still
/// names every order not sent (Claude r7).
#[test]
fn an_unconfirmed_later_chunk_names_the_orders_not_sent() {
    let mut h = alt_markets(11);
    for n in 0..11 {
        held_take_profit(&mut h, n, 300 + n);
    }
    let mut orders: Vec<_> = (0..11).map(full_stop).collect();
    orders.push(full_stop(0));
    place_orders(&mut h, orders);
    let (cancels, placed) = answer_scripted(&mut h, |cancel, n, _| {
        (cancel && n == 2).then(|| (503, "Service Unavailable".to_owned()))
    });
    assert_eq!(cancels, 2);
    assert_eq!(placed.len(), 10);
    let failure = h.failures.last().unwrap();
    assert_eq!(failure.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert!(
        failure
            .message
            .contains("The orders for ALT10USDT, ALT0USDT were not sent"),
        "{}",
        failure.message
    );
}

/// An early stop still sends every queued placement that needs no unsent chunk, in
/// master's order: an independent sized stop goes as well as the owed merge (Codex r6 #2).
#[test]
fn an_early_stop_still_sends_independent_placements() {
    let mut h = alt_markets(13);
    for n in 0..11 {
        held_take_profit(&mut h, n, 300 + n);
    }
    let mut orders: Vec<_> = (0..11).map(full_stop).collect();
    orders.push(full_stop(0));
    orders.push(serde_json::json!({"symbol":"ALT12USDT","type":"stop_market","side":"sell","amount":2,"price":53000}));
    place_orders(&mut h, orders);
    let first = h.take("cancel-tpsl");
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(first.body.as_deref().unwrap()).unwrap();
    let acks: Vec<_> = rows
        .iter()
        .map(|row| serde_json::json!({"tpslId":row["tpslId"],"code":"0"}))
        .collect();
    h.respond(
        first,
        &serde_json::json!({"code":"0","data":acks}).to_string(),
    );
    h.ws(&alt_change(10, 310, false));
    resume_after(&mut h, 1000.0);
    let (cancels, placed) = answer_requests(&mut h);
    assert!(cancels.is_empty());
    let mut expected: Vec<String> = (0..10).map(|n| format!("ALT{n}-USDT")).collect();
    expected.extend(["ALT0-USDT".into(), "ALT12-USDT".into()]);
    assert_eq!(placed, expected);
    assert_eq!(
        h.failures.last().unwrap().message,
        "BloFin protection changed before cancel; The orders for ALT10USDT were not sent. Check Open Orders."
    );
}

/// A chunk BloFin accepts in part cancelled the accepted rows' held legs: their put-backs
/// still go, and the refused rows' still-live legs are named with the unsent chunk's
/// (CodeRabbit on #4432).
#[test]
fn a_partly_refused_chunk_still_puts_back_its_accepted_rows() {
    let mut h = alt_markets(11);
    for n in 0..11 {
        held_take_profit(&mut h, n, 300 + n);
    }
    place_orders(&mut h, (0..11).map(full_stop).collect());
    let first = h.take("cancel-tpsl");
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(first.body.as_deref().unwrap()).unwrap();
    let answers: Vec<_> = rows
        .iter()
        .enumerate()
        .map(|(n, row)| {
            if n < 5 {
                serde_json::json!({"tpslId":row["tpslId"],"code":"0"})
            } else {
                serde_json::json!({"tpslId":row["tpslId"],"code":"102015","msg":"cancel refused"})
            }
        })
        .collect();
    h.respond(
        first,
        &serde_json::json!({"code":"2","msg":"partially succeeded","data":answers}).to_string(),
    );
    let (cancels, placed) = answer_requests(&mut h);
    assert!(cancels.is_empty());
    assert_eq!(
        placed,
        (0..5).map(|n| format!("ALT{n}-USDT")).collect::<Vec<_>>()
    );
    for id in 305..311 {
        assert!(
            h.e.store()
                .order(&format!("{id}__take_profit"))
                .is_some_and(|o| o.status == safe_cex_engine::model::OrderStatus::Open),
            "{id}"
        );
    }
    let message = &h.failures.last().unwrap().message;
    assert!(
        message.ends_with(
            "The orders for ALT5USDT, ALT6USDT, ALT7USDT, ALT8USDT, ALT9USDT, ALT10USDT were not sent"
        ),
        "{message}"
    );
}

/// An unknown cancel outcome is no refusal: nothing more is sent, not even put-backs of
/// rows BloFin accepted, and the command ends Unknown (TEAL-868).
#[test]
fn an_unknown_chunk_outcome_sends_nothing_more() {
    let mut h = alt_markets(11);
    for n in 0..11 {
        held_take_profit(&mut h, n, 300 + n);
    }
    place_orders(&mut h, (0..11).map(full_stop).collect());
    let first = h.take("cancel-tpsl");
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(first.body.as_deref().unwrap()).unwrap();
    let answers: Vec<_> = rows
        .iter()
        .enumerate()
        .map(|(n, row)| {
            let code = if n < 9 { "0" } else { "599999" };
            serde_json::json!({"tpslId":row["tpslId"],"code":code,"msg":"unlisted"})
        })
        .collect();
    h.respond(
        first,
        &serde_json::json!({"code":"2","msg":"partially succeeded","data":answers}).to_string(),
    );
    let (cancels, placed) = answer_requests(&mut h);
    assert!(cancels.is_empty());
    assert!(placed.is_empty(), "{placed:?}");
    // Nothing was salvaged: every order is named in master's order, none dropped first.
    let symbols: Vec<String> = (0..11).map(|n| format!("ALT{n}USDT")).collect();
    assert_eq!(
        h.failures.last().unwrap().message,
        format!(
            "We couldn’t confirm this change; The orders for {} were not sent. Check your open orders before trying again.",
            symbols.join(", ")
        )
    );
    assert_eq!(
        h.failures.last().unwrap().outcome,
        Some(safe_cex_engine::Outcome::Unknown)
    );
}

/// A first chunk the release check refuses sends nothing, and every order is named.
#[test]
fn a_veto_of_the_first_chunk_names_every_order() {
    let mut h = alt_markets(3);
    for n in 0..3 {
        held_take_profit(&mut h, n, 300 + n);
    }
    h.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: serde_json::from_value((0..3).map(full_stop).collect::<Vec<_>>().into())
                .unwrap(),
        }),
    );
    h.ws(&alt_change(1, 301, false));
    assert!(h.pending.is_empty());
    assert_eq!(
        h.failures.last().unwrap().message,
        "BloFin protection changed before cancel; The orders for ALT0USDT, ALT1USDT, ALT2USDT were not sent. Check Open Orders."
    );
}

/// Cancel chunks go in master's order: a chunk no placement waits on never overtakes an
/// earlier one (TEAL-868); a refused first chunk does not stop the later one (TEAL-1169).
#[test]
fn a_later_cancel_chunk_never_overtakes_an_earlier_one() {
    let mut h = alt_markets(1);
    for id in 100..110 {
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","tpslId":"{id}","side":"sell","size":"4","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"}}]}}"#
        ));
    }
    held_take_profit(&mut h, 0, 120);
    let mut ids: Vec<String> = (100..110).map(|id| format!("{id}__take_profit")).collect();
    ids.push("120__take_profit".into());
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders { command: 7, ids }),
    );
    h.collect();
    let first = h.take("cancel-tpsl");
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(first.body.as_deref().unwrap()).unwrap();
    assert_eq!(rows.len(), 10);
    assert_eq!(rows[0]["tpslId"], "100");
    h.respond(
        first,
        r#"{"code":"102015","msg":"cancel refused","data":null}"#,
    );
    // Refused for good, so the later chunk follows it, and no put-back duplicates a stop.
    let (at, timer) = h
        .actions
        .iter()
        .rev()
        .find_map(|action| match action {
            safe_cex_engine::Action::SetTimer { timer, at_ms } if *at_ms == h.now + 1000.0 => {
                Some((*at_ms, *timer))
            }
            _ => None,
        })
        .expect("the later chunk is scheduled");
    h.handle(at, Event::TimerFired { timer });
    h.collect();
    h.reply(
        "cancel-tpsl",
        r#"{"code":"0","data":[{"tpslId":"120","code":"0","msg":"success"}]}"#,
    );
    assert!(h.pending.is_empty(), "no put-back is sent");
    let message = &h.failures.last().unwrap().message;
    assert_eq!(h.failures.last().unwrap().outcome, None, "{message}");
    for id in 100..110 {
        assert!(message.contains(&format!("order {id} ")), "{message}");
    }
    assert!(!message.contains("120"), "{message}");
    let status = |id: &str| h.e.store().order(id).unwrap().status;
    assert_eq!(
        status("120__take_profit"),
        safe_cex_engine::model::OrderStatus::Canceled
    );
    assert_eq!(
        status("100__take_profit"),
        safe_cex_engine::model::OrderStatus::Open
    );
}

/// Chunk membership is BloFin's real one, after a repeated held target is sent once:
/// with eight or nine distinct targets before it, a two-leg merge lands in one chunk or
/// is split exactly as the cancel bodies are.
#[test]
fn chunk_membership_follows_the_deduplicated_cancel_list() {
    for (singles, split) in [(7usize, false), (8, true)] {
        let mut h = alt_markets(singles + 2);
        held_take_profit(&mut h, 0, 300);
        for n in 1..=singles {
            held_take_profit(&mut h, n, 300 + n);
        }
        let double = singles + 1;
        held_take_profit(&mut h, double, 390);
        held_take_profit(&mut h, double, 391);
        // ALT0 is merged twice, so 300 repeats in the cancel list but is sent once.
        let mut orders = vec![full_stop(0), full_stop(0)];
        orders.extend((1..=singles).map(full_stop));
        orders.push(full_stop(double));
        place_orders(&mut h, orders);
        let cancels = answer_all(&mut h);
        if split {
            assert!(cancels.is_empty(), "{singles}: {cancels:?}");
            // ALT0's two merges are named once.
            let message = &h.failures.last().unwrap().message;
            assert!(
                message.contains("more than one whole-position TP/SL to merge, so the orders for ALT0USDT, ALT1USDT,"),
                "{message}"
            );
        } else {
            assert_eq!(cancels.len(), 1, "{singles}");
            assert_eq!(cancels[0].len(), singles + 3, "{singles}");
            assert!(h.failures.is_empty(), "{singles}: {:?}", h.failures.last());
        }
    }
}

/// Placements keep master's order: each merge's cancel goes just before it, and a
/// refused later order cannot undo merges master would already have placed (TEAL-868).
#[test]
fn placements_keep_master_order_around_their_cancel() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","slTriggerPrice":"54900","slTriggerPriceType":"mark","state":"live"}]}"#);
    let orders = serde_json::from_str(r#"[{"symbol":"BTCUSDT","type":"take_profit_market","side":"sell","amount":0,"price":66000},{"symbol":"BTCUSDT","type":"take_profit_market","side":"sell","amount":0,"price":67000},{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":2,"price":53000}]"#).unwrap();
    h.handle(
        1.0,
        Event::Command(Command::PlaceOrders { command: 7, orders }),
    );
    h.collect();
    h.reply(
        "cancel-tpsl",
        r#"{"code":"0","data":[{"tpslId":"91","code":"0"}]}"#,
    );
    resume_after(&mut h, 1000.0);
    for (n, take_profit) in ["66000", "67000"].into_iter().enumerate() {
        let request = h.take("order-tpsl");
        let merged: serde_json::Value =
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(merged["tpTriggerPrice"], take_profit);
        assert_eq!(merged["slTriggerPrice"], "54900");
        h.accept_tpsl(request, 95 + n);
        resume_after(&mut h, 350.0);
    }
    let request = h.take("order-tpsl");
    let sized: serde_json::Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(sized["slTriggerPrice"], "53000");
    h.respond(
        request,
        r#"{"code":"102014","msg":"order refused","data":null}"#,
    );
    // Both merges were accepted before the refusal, as on master.
    assert_eq!(
        h.requests
            .iter()
            .filter(|(_, path)| path.contains("order-tpsl"))
            .count(),
        3
    );
    assert!(h.failures.last().unwrap().message.contains("order refused"));
}

#[test]
fn a_stop_beside_a_merge_goes_before_the_merge_cancel() {
    for case in ["merge refused", "held stop changed"] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        let stop = r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"}]}"#;
        h.ws(stop);
        let orders = serde_json::from_str(r#"[{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":2,"price":53000},{"symbol":"BTCUSDT","type":"take_profit_market","side":"sell","amount":0,"price":66000}]"#).unwrap();
        h.handle(
            1.0,
            Event::Command(Command::PlaceOrders { command: 7, orders }),
        );
        h.collect();
        let request = h.take("order-tpsl");
        let sized: serde_json::Value =
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(sized["slTriggerPrice"], "53000");
        assert!(sized.get("tpTriggerPrice").is_none());
        h.accept_tpsl(request, "95");
        if case == "held stop changed" {
            h.ws(&stop.replace("55000", "54900"));
        }
        resume_after(&mut h, 350.0);
        if case == "merge refused" {
            h.reply(
                "cancel-tpsl",
                r#"{"code":"0","data":[{"tpslId":"91","code":"0"}]}"#,
            );
            resume_after(&mut h, 1000.0);
            let request = h.take("order-tpsl");
            let merged: serde_json::Value =
                serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
            assert_eq!(merged["tpTriggerPrice"], "66000");
            assert_eq!(merged["slTriggerPrice"], "55000");
            h.respond(
                request,
                r#"{"code":"102014","msg":"order refused","data":null}"#,
            );
        }
        assert_eq!(
            h.requests
                .iter()
                .filter(|(_, path)| path.contains("cancel-tpsl"))
                .count(),
            usize::from(case == "merge refused"),
            "{case}"
        );
        // The sized stop is the first write, so it stands either way.
        let first_write = h
            .requests
            .iter()
            .find(|(method, _)| *method == safe_cex_engine::Method::Post)
            .unwrap();
        assert!(first_write.1.contains("order-tpsl"), "{case}");
        assert!(h.failures.last().is_some(), "{case}");
    }
}

#[test]
fn a_command_of_only_a_split_merge_sends_nothing() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    for id in 100..111 {
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","tpslId":"{id}","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"66000","state":"live"}}]}}"#
        ));
    }
    let orders = serde_json::from_str(
        r#"[{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":55000}]"#,
    )
    .unwrap();
    h.handle(
        1.0,
        Event::Command(Command::PlaceOrders { command: 7, orders }),
    );
    h.collect();
    // Its eleven held legs take two cancel chunks: the merge alone is the command.
    assert!(
        h.requests
            .iter()
            .all(|(method, _)| *method == safe_cex_engine::Method::Get)
    );
    let error = h.failures.last().unwrap();
    assert_eq!(
        error.message,
        "BloFin shows more than one whole-position TP/SL to merge, so the orders for BTCUSDT were not sent. Check Open Orders."
    );
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
}

/// A put-back waits for every chunk up to its own: here an earlier chunk with nothing to
/// put back still goes first, in master's chunk order (TEAL-868).
#[test]
fn a_put_back_waits_for_every_earlier_chunk() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    for id in 200..210 {
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","tpslId":"{id}","side":"sell","size":"4","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","state":"live"}}]}}"#
        ));
    }
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"100","side":"sell","size":"4","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"}]}"#);
    let mut ids: Vec<String> = (200..210).map(|id| format!("{id}__take_profit")).collect();
    ids.push("100__take_profit".into());
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders { command: 7, ids }),
    );
    h.collect();
    let mut paths = Vec::new();
    for _ in 0..3 {
        let request = h.pending.remove(0);
        let path = request
            .url
            .split('?')
            .next()
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap()
            .to_owned();
        let body: serde_json::Value =
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        let reply = if path == "cancel-tpsl" {
            let rows: Vec<_> = body
                .as_array()
                .unwrap()
                .iter()
                .map(|row| serde_json::json!({"tpslId":row["tpslId"],"code":"0"}))
                .collect();
            paths.push(format!("{path}:{}", rows.len()));
            serde_json::json!({"code":"0","data":rows}).to_string()
        } else {
            assert_eq!(body["slTriggerPrice"], "55000");
            paths.push(path);
            tpsl_placement_ack(&request, 300)
        };
        h.respond(request, &reply);
        if paths.len() < 3 {
            resume_after(&mut h, 1000.0);
        }
    }
    assert_eq!(paths, ["cancel-tpsl:10", "cancel-tpsl:1", "order-tpsl"]);
    assert!(h.failures.is_empty(), "{:?}", h.failures.last());
}

// TEAL-1194: BloFin only read the trigger of a `conditional`, so a triggered limit rested plainly.
#[test]
fn an_entry_with_a_trigger_is_a_trigger_order() {
    for (kind, order_price) in [("limit", "60000"), ("market", "-1")] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        place(
            &mut h,
            &format!(
                r#"[{{"symbol":"BTCUSDT","type":"{kind}","side":"sell","amount":1,"price":60000,"triggerPrice":62000,"reduceOnly":true}}]"#
            ),
        );
        let r = h.take("order-algo");
        let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
        assert_eq!(p["orderType"], "trigger");
        assert_eq!(p["triggerPrice"], "62000");
        assert_eq!(p["orderPrice"], order_price);
        assert_eq!(p["reduceOnly"], "true");
    }
}

/// `effective` says that an order triggered, not that it is over: it may rest on. Told before the
/// placement is answered, cancel all still asks for it. A filled one it leaves alone.
#[test]
fn cancel_all_asks_for_a_stop_that_took_effect_before_its_answer() {
    for (state, asked) in [("effective", true), ("filled", false)] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        let order = r#"[{"symbol":"BTCUSDT","type":"conditional","side":"sell","amount":1,"triggerPrice":55000,"reduceOnly":true,"price":54900}]"#;
        place(&mut h, order);
        let first = h.take("order-algo");
        h.ws(&format!(r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","algoId":"501","orderType":"trigger","side":"sell","size":"1","triggerPrice":"55000","orderPrice":"54900","triggerPriceType":"last","marginMode":"cross","positionSide":"net","reduceOnly":"true","state":"{state}"}}]}}"#));
        h.respond(first, r#"{"code":"0","data":{"algoId":"501","code":"0"}}"#);
        let orders = serde_json::from_str(order).unwrap();
        h.handle(
            1.0,
            Event::Command(Command::PlaceOrders { command: 8, orders }),
        );
        h.collect();
        let second = h.take("order-algo");
        let symbol = "BTCUSDT".into();
        h.handle(
            1.0,
            Event::Command(Command::CancelSymbolOrders { command: 9, symbol }),
        );
        h.collect();
        h.respond(second, r#"{"code":"0","data":{"algoId":"502","code":"0"}}"#);
        let cancels: Vec<_> = (h.pending.iter())
            .filter(|r| r.url.contains("cancel"))
            .map(|r| r.body.clone().unwrap())
            .collect();
        assert_eq!(cancels.len(), usize::from(asked), "{state}: {cancels:?}");
        assert!(
            cancels.iter().all(|body| body.contains("501")),
            "{cancels:?}"
        );
    }
}

/// An order the exchange has and our list lacks (TEAL-1215).
#[test]
fn a_cancel_all_asks_the_exchange_what_is_open() {
    use safe_cex_engine::test_support::cancel_all_with_an_empty_list;
    let mut h = Harness::new();
    h.seed();
    cancel_all_with_an_empty_list(&mut h.e, h.now, "BTCUSDT", |_| None)
        .asks_the_exchange("orders-pending");
}

/// What the extra look costs when the exchange's list shows nothing either (TEAL-1215).
#[test]
fn a_cancel_all_is_done_once_the_exchange_lists_nothing() {
    use safe_cex_engine::test_support::cancel_all_with_an_empty_list;
    let mut h = Harness::new();
    h.seed();
    cancel_all_with_an_empty_list(&mut h.e, h.now, "BTCUSDT", |r| {
        r.url
            .contains("-pending")
            .then(|| r#"{"code":"0","msg":"","data":[]}"#.to_owned())
    })
    .is_done_within(20.);
}

/// An order the exchange just accepted and no list shows yet: it is cancelled by its ID before any
/// list is read, and a list without it doesn't make it done (TEAL-1215).
#[test]
fn a_cancel_all_never_calls_an_unlisted_order_done() {
    use safe_cex_engine::test_support::cancel_all_after_placing;
    const ID: &str = "9001000001";
    let mut h = Harness::new();
    h.seed();
    let order = r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":60000}"#;
    cancel_all_after_placing(&mut h.e, h.now, Vec::new(), order, ID, |r| {
        if r.url.ends_with("/trade/order") || r.url.ends_with("/trade/batch-orders") {
            let sent: serde_json::Value = serde_json::from_str(r.body.as_deref()?).ok()?;
            let sent = sent.get(0).unwrap_or(&sent);
            let row = serde_json::json!({"orderId":ID,"clientOrderId":sent["clientOrderId"],"code":"0","msg":"success"});
            return Some(serde_json::json!({"code":"0","msg":"","data":[row]}).to_string());
        }
        let reads = r.url.contains("-pending");
        reads.then(|| r#"{"code":"0","msg":"","data":[]}"#.to_owned())
    })
    .cancels_by_id_first(ID);
}
