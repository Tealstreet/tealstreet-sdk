// Rule 5 (Sam, 2026-11-20): display pins move; outcome and no-resend assertions stay.
//! Signed request/acknowledgement behavior, independent of a live account.
use account_support::signer;
use safe_cex_engine::model::*;
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Notice, Outcome, Response};
use safe_cex_venue_txflow::{Options, TxFlow};
use serde_json::{Value, json};
#[path = "support/account.rs"]
mod account_support;
use account_support::{Plain, failures};
#[path = "support/unknown_outcome.rs"]
mod unknown_support;
const NOW: f64 = 1_800_000_000_000.0;
// Ordinary controls model an explicitly confirmed base-size market.
// Missing metadata is exercised separately and must never imply this value.
fn engine() -> Engine<TxFlow> {
    engine_with_margin_mode(Some(json!(false)))
}
fn engine_with_margin_mode(mode: Option<Value>) -> Engine<TxFlow> {
    engine_with(mode, signer::agent().0)
}
fn engine_with(
    mode: Option<Value>,
    provider: safe_cex_engine::signing::Provider,
) -> Engine<TxFlow> {
    let mut e = safe_cex_engine::test_support::seeded_engine(TxFlow::new(Options {
        testnet: true,
        application_id: Some("0x0000000000000000000000000000000000000001".into()),
        credentials: signer::identity(),
        ..Default::default()
    }));
    signer::start_with(&mut e, NOW, provider);
    let request = e
        .drain_plain()
        .find_map(|a| {
            if let Action::Http(r) = a {
                Some(r)
            } else {
                None
            }
        })
        .unwrap();
    let mut body = json!({"success":true,"code":0,"data":{"universe":[{"index":1,"name":"BTC-USDC","baseCurrency":"BTC","quoteCurrency":"USDC","currencyType":"usdc","delisted":false,"haltTrading":false,"basePrecision":0.001,"priceTick":0.1,"maxLeverage":50,"maxLimitOrderSize":100,"maxMarketOrderSize":50}]}});
    if let Some(mode) = mode {
        body["data"]["universe"][0]["useNotionalMargin"] = mode;
    }
    let body = body.to_string();
    e.handle(
        NOW,
        Event::HttpResponse {
            request: request.id,
            response: Response {
                status: 200,
                headers: "",
                body: &body,
            },
        },
    );
    let mut startup = signer::prepared_actions(&mut e, NOW);
    let ticker = startup
        .iter()
        .find_map(|action| match action {
            Action::Http(request) if account_support::kind(request) == "activeAssetCtx" => {
                Some(request.clone())
            }
            _ => None,
        })
        .unwrap();
    ack(
        &mut e,
        &ticker,
        200,
        r#"{"success":true,"code":0,"data":{"instrumentId":1}}"#,
    );
    let timer = e
        .drain_plain()
        .find_map(|a| {
            if let Action::SetTimer { timer, at_ms } = a {
                (at_ms == NOW + 25.0).then_some(timer)
            } else {
                None
            }
        })
        .unwrap();
    e.handle(NOW + 25.0, Event::TimerFired { timer });
    startup.extend(signer::prepared_actions(&mut e, NOW + 25.0));
    let initial = startup;
    let node = initial
        .iter()
        .find_map(|a| match a {
            Action::WsConnect { socket, url, .. } if url.ends_with("/ws") => Some(*socket),
            _ => None,
        })
        .unwrap();
    let reads = initial
        .into_iter()
        .filter_map(|a| {
            if let Action::Http(r) = a {
                Some(r)
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    e.handle(NOW + 25.0, Event::WsOpened { socket: node });
    for r in reads {
        e.handle(
            NOW + 25.0,
            Event::HttpFailed {
                request: r.id,
                error: "fixture initial read failed",
            },
        );
    }
    e.drain_plain().for_each(drop);
    e
}
fn opts(value: Value) -> PlaceOrderOpts {
    serde_json::from_value(value).unwrap()
}
fn limit(id: &str) -> PlaceOrderOpts {
    opts(
        json!({"symbol":"BTC-USDC","type":"limit","side":"buy","amount":0.01,"price":50000,"clientOrderId":id}),
    )
}
fn place(e: &mut Engine<TxFlow>, command: u32, orders: Vec<PlaceOrderOpts>) {
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders { command, orders }),
    );
}
fn write(e: &mut Engine<TxFlow>) -> HttpRequest {
    e.drain_plain()
        .find_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => Some(r),
            _ => None,
        })
        .expect("signed write")
}
fn ack(e: &mut Engine<TxFlow>, r: &HttpRequest, status: u16, body: &str) {
    e.handle(
        NOW,
        Event::HttpResponse {
            request: r.id,
            response: Response {
                status,
                headers: "",
                body,
            },
        },
    );
}
fn resting_order(e: &mut Engine<TxFlow>) {
    e.store_mut().upsert_order(Order {
        id: "99".into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTC-USDC".into(),
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        price: 50000.0,
        amount: 0.01,
        filled: 0.0,
        remaining: 0.01,
        reduce_only: false,
        close: None,
        client_order_id: Some("original".into()),
        time_in_force: None,
        last_update: NOW,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: Some(OrderExtra {
            take_profit_known: true,
            stop_loss_known: true,
            ..Default::default()
        }),
    });
}
fn assert_no_sizing_write(actions: &[Action], command: u32) {
    assert!(!actions.iter().any(|a| matches!(
        a,
        Action::Http(_) | Action::ManagedHttp(_) | Action::Sign { .. }
    )));
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: id, error }) if *id == command && error.outcome == Some(Outcome::NotSent) && error.message.contains("notional-margin"))));
}
fn refused_placements(mode: Option<Value>) {
    for order in [
        limit("margin-mode"),
        opts(
            json!({"symbol":"BTC-USDC","type":"market","side":"buy","amount":0.01,"clientOrderId":"margin-mode"}),
        ),
    ] {
        let mut e = engine_with_margin_mode(mode.clone());
        assert_eq!(e.store().markets().len(), 1);
        place(&mut e, 701, vec![order]);
        assert_no_sizing_write(&e.drain_actions().collect::<Vec<_>>(), 701);
    }
}
#[test]
fn missing_notional_margin_mode_keeps_public_market_but_refuses_placement() {
    refused_placements(None);
}
#[test]
fn null_notional_margin_mode_keeps_public_market_but_refuses_placement() {
    refused_placements(Some(Value::Null));
}
#[test]
fn notional_margin_true_refuses_placement_before_any_signing_or_http() {
    refused_placements(Some(json!(true)));
}
fn refused_amendments(mode: Option<Value>) {
    for amount in [None, Some(0.02)] {
        let mut e = engine_with_margin_mode(mode.clone());
        resting_order(&mut e);
        e.handle(
            NOW,
            Event::Command(Command::AmendOrder {
                command: 704,
                id: "99".into(),
                price: Some(50001.0),
                amount,
            }),
        );
        assert_no_sizing_write(&e.drain_actions().collect::<Vec<_>>(), 704);
    }
}
#[test]
fn missing_margin_mode_refuses_size_and_price_only_amendments() {
    refused_amendments(None);
}
#[test]
fn null_margin_mode_refuses_size_and_price_only_amendments() {
    refused_amendments(Some(Value::Null));
}
#[test]
fn notional_margin_true_refuses_size_and_price_only_amendments() {
    refused_amendments(Some(json!(true)));
}
#[test]
fn unknown_and_notional_margin_modes_still_allow_cancelling_native_ids() {
    for mode in [None, Some(Value::Null), Some(json!(true))] {
        let mut e = engine_with_margin_mode(mode);
        resting_order(&mut e);
        e.handle(
            NOW,
            Event::Command(Command::CancelOrders {
                command: 707,
                ids: vec!["99".into()],
            }),
        );
        let body: Value = serde_json::from_str(write(&mut e).body.as_deref().unwrap()).unwrap();
        assert_eq!(body["action"]["type"], "cancel");
        assert_eq!(body["action"]["cancels"][0]["o"], 99);
    }
}
#[test]
fn rowless_named_cancel_requires_algo_ownership_before_any_write() {
    // Beside a listed order only the missing one is refused (`several_cancelled`).
    for ids in [vec!["77"]] {
        let mut e = engine();
        resting_order(&mut e);
        e.handle(
            NOW,
            Event::Command(Command::CancelOrdersWithSymbols {
                command: 709,
                orders: ids
                    .iter()
                    .map(|id| CancelOrderRef {
                        id: (*id).into(),
                        symbol: "BTC-USDC".into(),
                    })
                    .collect(),
                own_orders: false,
            }),
        );
        let actions: Vec<_> = e.drain_actions().collect();
        assert!(
            !actions.iter().any(|a| matches!(a, Action::Http(_))),
            "{actions:?}"
        );
        let error = actions
            .iter()
            .find_map(|a| match a {
                Action::Notice(Notice::CommandFailed {
                    command: 709,
                    error,
                }) => Some(error),
                _ => None,
            })
            .expect("rowless cancel must be refused");
        assert!(error.message.contains("Order 77 not found"), "{error:?}");
        assert_eq!(error.outcome, Some(Outcome::NotSent));
        assert!(e.store().order("99").is_some());
    }
}

#[test]
fn algo_rowless_named_cancel_can_succeed() {
    let mut e = engine();
    e.handle(
        NOW,
        Event::Command(Command::CancelOrdersWithSymbols {
            command: 710,
            orders: vec![CancelOrderRef {
                id: "77".into(),
                symbol: "BTC-USDC".into(),
            }],
            own_orders: true,
        }),
    );
    let r = write(&mut e);
    let body: Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["action"]["cancels"][0], json!({"a":1,"o":77}));
    ack(
        &mut e,
        &r,
        200,
        r#"{"status":"ok","confirm":"executed","code":0,"data":{"type":"CancelOrder","data":{"statuses":["success"]}}}"#,
    );
    assert!(
        e.drain_plain()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 710, .. })))
    );
}

#[test]
fn listed_named_cancel_uses_stored_asset_for_either_caller() {
    for own_orders in [false, true] {
        let mut e = engine();
        resting_order(&mut e);
        e.handle(
            NOW,
            Event::Command(Command::CancelOrdersWithSymbols {
                command: 711,
                orders: vec![CancelOrderRef {
                    id: "99".into(),
                    symbol: "wrong-asset".into(),
                }],
                own_orders,
            }),
        );
        let r = write(&mut e);
        let body: Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["action"]["cancels"][0], json!({"a":1,"o":99}));
    }
}

// An algo's own rowless cancel retains the venue's unknown-order refusal.
#[test]
fn a_rowless_named_cancels_unknown_order_answer_is_rejected_never_cancelled() {
    let mut e = engine();
    e.handle(
        NOW,
        Event::Command(Command::CancelOrdersWithSymbols {
            command: 708,
            orders: vec![CancelOrderRef {
                id: "77".into(),
                symbol: "BTC-USDC".into(),
            }],
            own_orders: true,
        }),
    );
    let r = write(&mut e);
    let body: Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["action"]["type"], "cancel");
    assert_eq!(body["action"]["cancels"][0]["o"], 77);
    ack(
        &mut e,
        &r,
        200,
        r#"{"status":"ok","confirm":"executed","code":0,"data":{"type":"CancelOrder","data":{"statuses":[{"error":"Order was never placed, already canceled, or filled."}]}}}"#,
    );
    let [error] = failures(&mut e).try_into().unwrap();
    assert!(error.message.contains("never placed"), "{}", error.message);
    assert_eq!(error.outcome, Some(Outcome::Rejected));
}
#[test]
fn explicit_false_margin_mode_retains_placement_and_amendment() {
    let mut e = engine();
    place(&mut e, 705, vec![limit("base-size-control")]);
    assert!(
        write(&mut e)
            .body
            .as_deref()
            .unwrap()
            .contains("base-size-control")
    );
    let mut e = engine();
    resting_order(&mut e);
    e.handle(
        NOW,
        Event::Command(Command::AmendOrder {
            command: 706,
            id: "99".into(),
            price: Some(50001.0),
            amount: Some(0.02),
        }),
    );
    let r = write(&mut e);
    let body: Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["action"]["type"], "modify2");
    assert_eq!(body["action"]["order"]["s"], "0.02");
    ack(
        &mut e,
        &r,
        200,
        r#"{"status":"ok","confirm":"executed","code":0,"data":{"type":"Modify2","data":{"statuses":["success"]}}}"#,
    );
    // TEAL-215: a DELEGATED receipt settles applied only on the amended order's id.
    let observed = e.drain_plain().collect::<Vec<_>>();
    let results: Vec<_> = observed
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::CommandDone {
                command: 706,
                result,
            }) => Some(result.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(results, [r#"["99"]"#], "{observed:?}");
}
#[test]
fn every_order_without_a_caller_id_gets_a_distinct_native_cloid() {
    let mut e = engine();
    place(
        &mut e,
        6,
        vec![
            opts(
                json!({"symbol":"BTC-USDC","type":"limit","side":"buy","amount":0.01,"price":50000}),
            ),
            opts(json!({"symbol":"BTC-USDC","type":"market","side":"sell","amount":0.02})),
        ],
    );
    let request = write(&mut e);
    let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    let orders = body["action"]["orders"].as_array().unwrap();
    let ids: Vec<_> = orders
        .iter()
        .map(|order| order["c"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
    assert!(
        ids.iter()
            .all(|id| !id.is_empty() && id.len() <= 64 && !id.starts_with("0x"))
    );
}

#[test]
fn batch_receipts_match_all_caller_and_generated_ids_before_signed_http() {
    let mut e = engine();
    let mut generated = limit("unused");
    generated.client_order_id = None;
    place(&mut e, 91, vec![limit("caller-receipt"), generated]);
    let actions = e.drain_plain().collect::<Vec<_>>();
    let (write_at, request) = actions
        .iter()
        .enumerate()
        .find_map(|(i, action)| match action {
            Action::Http(request) if request.url.ends_with("/exchange") => Some((i, request)),
            _ => None,
        })
        .expect("signed placement");
    let (progress_at, receipts) = actions
        .iter()
        .enumerate()
        .find_map(|(i, action)| match action {
            Action::Notice(Notice::CommandProgress {
                command: 91,
                receipts,
            }) => Some((i, receipts)),
            _ => None,
        })
        .expect("batch identities");
    assert!(progress_at < write_at);
    #[derive(serde::Deserialize)]
    struct Envelope {
        action: OrderAction,
    }
    #[derive(serde::Deserialize)]
    struct OrderAction {
        orders: Vec<NativeOrder>,
    }
    #[derive(serde::Deserialize)]
    struct NativeOrder {
        c: String,
    }
    let body: Envelope = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(body.action.orders[0].c, "caller-receipt");
    assert!(body.action.orders[1].c.starts_with("ts_"));
    assert_eq!(
        receipts,
        &body
            .action
            .orders
            .into_iter()
            .map(|order| OrderIdentityReceipt {
                symbol: "BTC-USDC".into(),
                kind: OrderIdentityKind::ClientOrderId,
                identity: order.c,
            })
            .collect::<Vec<_>>()
    );
}

#[test]
fn complete_batch_preflight_rejects_invalid_last_shape_without_writes() {
    let mut e = engine();
    place(
        &mut e,
        7,
        vec![
            limit("good"),
            opts(
                json!({"symbol":"BTC-USDC","type":"stop_market","side":"sell","amount":0.01,"price":45000}),
            ),
        ],
    );
    let actions = e.drain_plain().collect::<Vec<_>>();
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
    );
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 7, .. })))
    );
}
#[test]
fn request_preserves_caller_id_and_confirm_executed_but_ack_never_fabricates_oid() {
    let mut e = engine();
    place(&mut e, 7, vec![limit("caller-Ä")]);
    let r = write(&mut e);
    let body: Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    assert_eq!(body["action"]["orders"][0]["c"], "caller-Ä");
    assert_eq!(body["action"]["orders"][0]["a"], 1);
    assert_eq!(body["confirm"], "executed");
    assert!(body["nonce"].as_u64().unwrap() >= NOW as u64);
    assert!(
        r.headers
            .iter()
            .any(|(k, v)| *k == "x-api-version" && v == "2026-08-16")
    );
    ack(
        &mut e,
        &r,
        200,
        r#"{"status":"ok","confirm":"executed","code":0,"data":{"type":"PlaceOrder","data":{"statuses":["success"]}}}"#,
    );
    assert!(!e.drain_plain().any(|a| matches!(
        a,
        Action::Notice(
            Notice::CommandDone { command: 7, .. } | Notice::CommandFailed { command: 7, .. }
        )
    )));
    assert!(e.store().orders().is_empty());
}
#[test]
fn authoritative_read_resolves_native_ids_in_requested_order() {
    let mut e = engine();
    place(&mut e, 7, vec![limit("first"), limit("second")]);
    let r = write(&mut e);
    ack(
        &mut e,
        &r,
        200,
        r#"{"status":"ok","confirm":"executed","code":0,"data":{"type":"PlaceOrder","data":{"statuses":["success"]}}}"#,
    );
    let read = e
        .drain_plain()
        .find_map(|a| match a {
            Action::Http(r)
                if r.body
                    .as_ref()
                    .is_some_and(|b| b.contains("frontendOpenOrders")) =>
            {
                Some(r)
            }
            _ => None,
        })
        .expect("reconciliation read");
    let order = |oid: u64, cloid: &str| json!({"asset":1,"oid":oid,"side":"B","orderType":"Limit","limitPx":"50000","origSz":"0.01","sz":"0.01","timestamp":NOW,"cloid":cloid,"state":"Open","tif":"GTC","children":null});
    let body = json!({"success":true,"code":0,"data":[order(22,"second"),order(11,"first")],"hasMore":false}).to_string();
    ack(&mut e, &read, 200, &body);
    let observed = e.drain_plain().collect::<Vec<_>>();
    assert!(observed.iter().any(|a| matches!(a,Action::Notice(Notice::CommandDone {command:7,result:ids}) if ids == r#"["11","22"]"#)), "{observed:?}");
}

fn placement_batch_boundary(count: usize) {
    let mut e = engine();
    let ids = (0..count).map(|i| format!("batch-{i}")).collect::<Vec<_>>();
    place(&mut e, 71, ids.iter().map(|id| limit(id)).collect());
    let mut request = write(&mut e);
    let mut now = NOW;
    let mut sizes = vec![];
    for (batch, end) in [50.min(count), count].into_iter().enumerate() {
        if batch == 1 && count <= 50 {
            break;
        }
        let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        let orders = body["action"]["orders"].as_array().unwrap();
        sizes.push(orders.len());
        assert_eq!(
            orders.len(),
            if batch == 0 {
                50.min(count)
            } else {
                count - 50
            }
        );
        account_support::reply_at(
            &mut e,
            &request,
            now,
            200,
            r#"{"status":"ok","confirm":"executed","code":0,"data":{"type":"PlaceOrder","data":{"statuses":["success"]}}}"#,
        );
        let mut observed = signer::prepared_actions(&mut e, now);
        let read = observed
            .iter()
            .find_map(|action| match action {
                Action::Http(read) if account_support::kind(read) == "frontendOpenOrders" => {
                    Some(read.clone())
                }
                _ => None,
            })
            .expect("authoritative identity read");
        // Each batch gets its own full reconciliation budget; no successor may
        // issue while this batch's native identities remain unresolved.
        for _ in 0..if batch == 0 { 3 } else { 6 } {
            let at = now + 300.;
            let timer = observed
                .iter()
                .rev()
                .find_map(|action| match action {
                    Action::SetTimer { timer, at_ms } if *at_ms == at => Some(*timer),
                    _ => None,
                })
                .expect("batch reconciliation timer");
            e.handle(at, Event::TimerFired { timer });
            now = at;
            observed.extend(signer::prepared_actions(&mut e, now));
            assert!(
                !observed.iter().any(
                    |action| matches!(action, Action::Http(r) if r.url.ends_with("/exchange"))
                )
            );
            assert!(!observed.iter().any(|action| matches!(
                action,
                Action::Notice(
                    Notice::CommandDone { command: 71, .. }
                        | Notice::CommandFailed { command: 71, .. }
                )
            )));
        }
        let rows = (0..end)
            .rev()
            .map(|i| {
                json!({"asset":1,"oid":10000+i,"side":"B","orderType":"Limit",
            "limitPx":"50000","origSz":"0.01","sz":"0.01","timestamp":NOW,"cloid":ids[i],
            "state":"Open","tif":"GTC","children":null})
            })
            .collect::<Vec<_>>();
        account_support::reply_at(
            &mut e,
            &read,
            now,
            200,
            &json!({"success":true,"code":0,"data":rows}).to_string(),
        );
        let observed = signer::prepared_actions(&mut e, now);
        assert!(
            !observed.iter().any(|action| matches!(
                action,
                Action::Notice(Notice::CommandFailed { command: 71, .. })
            )),
            "{observed:?}"
        );
        if end < count {
            assert!(!observed.iter().any(|action| matches!(
                action,
                Action::Notice(Notice::CommandDone { command: 71, .. })
            )));
            request = observed
                .into_iter()
                .find_map(|action| match action {
                    Action::Http(request) if request.url.ends_with("/exchange") => Some(request),
                    _ => None,
                })
                .expect("successor only after first native identities");
        } else {
            let results = observed
                .into_iter()
                .filter_map(|action| match action {
                    Action::Notice(Notice::CommandDone {
                        command: 71,
                        result,
                    }) => Some(result),
                    _ => None,
                })
                .collect::<Vec<_>>();
            let expected = (0..count)
                .map(|i| (10000 + i).to_string())
                .collect::<Vec<_>>();
            assert_eq!(results, [serde_json::to_string(&expected).unwrap()]);
        }
    }
    assert_eq!(sizes, if count == 50 { vec![50] } else { vec![50, 1] });
}

#[test]
fn fifty_orders_resolve_as_one_bounded_native_batch() {
    placement_batch_boundary(50);
}

#[test]
fn fifty_one_orders_wait_for_each_batch_and_return_ordered_native_ids() {
    placement_batch_boundary(51);
}

#[test]
fn unknown_first_batch_never_releases_the_second_batch() {
    for status in [None, Some(202), Some(200)] {
        let mut e = engine();
        place(
            &mut e,
            72,
            (0..51).map(|i| limit(&format!("unknown-{i}"))).collect(),
        );
        let request = write(&mut e);
        if let Some(status) = status {
            ack(
                &mut e,
                &request,
                status,
                if status == 200 {
                    r#"{"status":"ok","confirm":"executed","code":0,"data":{"type":"PlaceOrder","data":{"statuses":["success"]}}}"#
                } else {
                    r#"{"status":"ok","code":0}"#
                },
            );
        } else {
            e.handle(
                NOW,
                Event::HttpFailed {
                    request: request.id,
                    error: "lost batch acknowledgement",
                },
            );
        }
        let mut observed = e.drain_plain().collect::<Vec<_>>();
        if status == Some(200) {
            for tick in 1..=8 {
                let now = NOW + 300. * f64::from(tick);
                let timer = observed
                    .iter()
                    .rev()
                    .find_map(|action| match action {
                        Action::SetTimer { timer, at_ms } if *at_ms == now => Some(*timer),
                        _ => None,
                    })
                    .expect("bounded identity reconciliation");
                e.handle(now, Event::TimerFired { timer });
                observed.extend(signer::prepared_actions(&mut e, now));
            }
        }
        assert!(
            !observed
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
        );
        let errors = observed
            .iter()
            .filter_map(|action| match action {
                Action::Notice(Notice::CommandFailed { command: 72, error }) => Some(error),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].outcome, Some(Outcome::Unknown));
    }
}

#[test]
fn duplicate_caller_ids_across_native_chunks_refuse_before_the_first_write() {
    let mut e = engine();
    let mut orders = (0..51)
        .map(|i| limit(&format!("duplicate-{i}")))
        .collect::<Vec<_>>();
    orders[50].client_order_id = orders[0].client_order_id.clone();
    place(&mut e, 73, orders);
    let observed = e.drain_plain().collect::<Vec<_>>();
    assert!(
        !observed
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
    );
    assert!(
        observed
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 73, .. })))
    );
}
#[test]
fn pending_execution_never_retries_write_and_releases_command_as_uncertain() {
    let mut e = engine();
    place(&mut e, 7, vec![limit("queued")]);
    let r = write(&mut e);
    ack(
        &mut e,
        &r,
        202,
        r#"{"status":"pending","txHash":"fixture"}"#,
    );
    let actions = e.drain_actions().collect::<Vec<_>>();
    assert!(actions.iter().any(
        |a| matches!(a, Action::Notice(Notice::CommandFailed { command: 7, error })
        if error.message.contains("confirm") && error.outcome == Some(Outcome::Unknown))
    ));
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a,Action::Http(r) if r.url.ends_with("/exchange")))
    );
}
#[test]
fn unconfirmed_consensus_success_is_not_executed_success() {
    let mut e = engine();
    place(&mut e, 7, vec![limit("consensus-only")]);
    let r = write(&mut e);
    ack(
        &mut e,
        &r,
        200,
        r#"{"status":"ok","code":0,"data":{"type":"PlaceOrder","data":{"statuses":["success"]}}}"#,
    );
    assert!(e.drain_actions().any(
        |a| matches!(a, Action::Notice(Notice::CommandFailed { command: 7, error })
        if error.message.contains("confirm") && error.outcome == Some(Outcome::Unknown))
    ));
}
#[test]
fn explicit_rejections_are_rejected_and_lost_responses_are_unknown() {
    let mut e = engine();
    place(&mut e, 7, vec![limit("rejected")]);
    let r = write(&mut e);
    ack(
        &mut e,
        &r,
        200,
        r#"{"status":"err","message":"Insufficient margin"}"#,
    );
    let [error] = failures(&mut e).try_into().unwrap();
    assert_eq!(error.legacy_text(), "Insufficient margin");
    // A top-level `status: "err"` is TxFlow's explicit refusal.
    assert_eq!(error.outcome, Some(Outcome::Rejected));

    let mut e = engine();
    place(&mut e, 8, vec![limit("lost")]);
    let r = write(&mut e);
    e.handle(
        NOW,
        Event::HttpFailed {
            request: r.id,
            error: "connection reset",
        },
    );
    let [error] = failures(&mut e).try_into().unwrap();
    // The engine selects the physical transport error over the venue fallback.
    // Reconciliation remains required by the Unknown outcome below.
    assert_eq!(error.message, "connection reset");
    assert_eq!(
        (error.kind, error.outcome),
        (
            Some(safe_cex_engine::ErrorKind::Network),
            Some(Outcome::Unknown)
        )
    );
}

#[test]
fn unknown_telemetry_native_decode_transport_and_refusal_are_once_only() {
    for (status, body, expected) in [
        (
            200,
            "hostile https://venue.test/exchange?signature=payload body={}",
            Some(Outcome::Unknown),
        ),
        (503, "hostile body={}", Some(Outcome::Unknown)),
        (
            200,
            r#"{"status":"err","message":"hostile?signature=payload"}"#,
            Some(Outcome::Rejected),
        ),
    ] {
        let mut e = engine();
        place(&mut e, 77, vec![limit("hostile?signature=payload")]);
        let r = write(&mut e);
        ack(&mut e, &r, status, body);
        let actions = e.drain_plain().collect::<Vec<_>>();
        assert!(actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 77, error }) if error.outcome == expected)));
        if expected == Some(Outcome::Unknown) {
            unknown_support::assert_unknown_event(&actions, Some(r.id), 77);
            let observed_status = unknown_support::unknown_events(&actions)[0]
                .fields
                .iter()
                .find(|(key, _)| *key == "status")
                .map(|(_, value)| value.clone());
            // Managed delivery seals 503 in the engine, whose hook carries the status.
            assert_eq!(observed_status, Some(u32::from(status).into()));
        } else {
            assert!(unknown_support::unknown_events(&actions).is_empty());
        }
        ack(&mut e, &r, status, body);
        e.handle(
            NOW,
            Event::HttpFailed {
                request: r.id,
                error: "late hostile?signature=payload",
            },
        );
        assert!(unknown_support::unknown_events(&e.drain_plain().collect::<Vec<_>>()).is_empty());
    }
    let mut e = engine();
    place(&mut e, 78, vec![limit("lost")]);
    let r = write(&mut e);
    e.handle(
        NOW,
        Event::HttpFailed {
            request: r.id,
            error: "hostile https://venue.test/exchange?signature=payload body={}",
        },
    );
    let actions = e.drain_plain().collect::<Vec<_>>();
    unknown_support::assert_unknown_event(&actions, Some(r.id), 78);
    assert!(
        !unknown_support::unknown_events(&actions)[0]
            .fields
            .iter()
            .any(|(key, _)| *key == "status")
    );
}

#[test]
fn unknown_telemetry_waits_for_identity_reconciliation_to_finish() {
    let mut e = engine();
    place(&mut e, 79, vec![limit("unresolved")]);
    let r = write(&mut e);
    ack(
        &mut e,
        &r,
        200,
        r#"{"status":"ok","confirm":"executed","code":0,"data":{"type":"PlaceOrder","data":{"statuses":["success"]}}}"#,
    );
    let mut actions = e.drain_plain().collect::<Vec<_>>();
    for attempt in 1..=8 {
        assert!(unknown_support::unknown_events(&actions).is_empty());
        let now = NOW + f64::from(attempt) * 300.;
        let timer = actions
            .iter()
            .find_map(|a| match a {
                Action::SetTimer { timer, at_ms } if *at_ms == now => Some(*timer),
                _ => None,
            })
            .expect("bounded identity reconciliation timer");
        e.handle(now, Event::TimerFired { timer });
        actions = e.drain_plain().collect();
    }
    unknown_support::assert_unknown_event(&actions, Some(r.id), 79);
    assert!(
        unknown_support::unknown_events(&actions)[0]
            .fields
            .contains(&("status", 200u32.into()))
    );
    assert!(
        unknown_support::unknown_events(&actions)[0]
            .fields
            .contains(&("placedOrderIds", "".into()))
    );
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
    );
    let mut e = engine();
    let mut invalid = limit("not-sent");
    invalid.amount = 0.;
    place(&mut e, 80, vec![invalid]);
    let actions = e.drain_plain().collect::<Vec<_>>();
    assert!(unknown_support::unknown_events(&actions).is_empty());
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 80, error }) if error.outcome == Some(Outcome::NotSent))));
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
    );
}
#[test]
fn duplicate_id_is_rejected_while_first_placement_is_inflight() {
    let mut e = engine();
    place(&mut e, 7, vec![limit("same-id")]);
    let _r = write(&mut e);
    place(&mut e, 8, vec![limit("same-id")]);
    assert!(e.drain_plain().any(|a| matches!(a,Action::Notice(Notice::CommandFailed { command: 8, error: e }) if e.legacy_text().contains("Duplicate"))));
}
#[test]
fn queued_amend_revalidates_children_before_signing_and_never_clears_new_protection() {
    let mut e = engine();
    resting_order(&mut e);
    place(&mut e, 7, vec![limit("blocking")]);
    let r = write(&mut e);
    e.handle(
        NOW,
        Event::Command(Command::AmendOrder {
            command: 8,
            id: "99".into(),
            price: Some(50001.0),
            amount: None,
        }),
    );
    e.store_mut().update_order("99", |o| {
        o.extra.as_mut().unwrap().take_profit_known = false
    });
    ack(
        &mut e,
        &r,
        202,
        r#"{"status":"pending","txHash":"fixture"}"#,
    );
    let mut actions = e.drain_plain().collect::<Vec<_>>();
    if let Some(timer) = actions.iter().find_map(|a| {
        if let Action::SetTimer { timer, at_ms } = a {
            (*at_ms == NOW + 110.0).then_some(*timer)
        } else {
            None
        }
    }) {
        e.handle(NOW + 110.0, Event::TimerFired { timer });
        actions.extend(e.drain_plain());
    }
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a,Action::Http(r) if r.url.ends_with("/exchange")))
    );
    assert!(actions.iter().any(|a|matches!(a,Action::Notice(Notice::CommandFailed { command: 8, error: e }) if e.legacy_text().contains("TP/SL"))));
}
#[test]
fn reserved_prefix_and_utf8_limit_fail_before_write() {
    for id in ["0xreserved".to_owned(), "é".repeat(33)] {
        let mut e = engine();
        place(&mut e, 7, vec![limit(&id)]);
        assert!(
            !e.drain_plain()
                .any(|a| matches!(a,Action::Http(r) if r.url.ends_with("/exchange")))
        );
    }
}
#[test]
fn bybit_controls_and_unknown_slippage_are_not_silently_dropped() {
    for opts in [
        json!({"symbol":"BTC-USDC","type":"limit","side":"buy","amount":0.01,"price":50000,"bybitSlippageToleranceTicks":1}),
        json!({"symbol":"BTC-USDC","type":"market","side":"buy","amount":0.01,"maxSlippagePct":4}),
    ] {
        let mut e = engine();
        place(&mut e, 7, vec![self::opts(opts)]);
        assert!(
            !e.drain_plain()
                .any(|a| matches!(a,Action::Http(r) if r.url.ends_with("/exchange")))
        );
    }
}

#[test]
fn unimplemented_request_commands_complete_with_errors_instead_of_hanging() {
    let mut e = engine();
    for command in [
        Command::FetchAccount { command: 91 },
        Command::FetchOrderBook {
            command: 91,
            symbol: "BTC-USDC".into(),
            limit: None,
        },
        Command::FetchLeverage {
            command: 91,
            symbol: "BTC-USDC".into(),
        },
        Command::FetchStpMode { command: 91 },
        Command::SetStpMode {
            command: 91,
            mode: StpMode::ExpireMaker,
        },
    ] {
        e.handle(NOW, Event::Command(command));
        let actions = e.drain_plain().collect::<Vec<_>>();
        assert_eq!(actions.iter().filter(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 91, error }) if !error.legacy_text().is_empty())).count(), 1);
        assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
    }
}

#[test]
fn fetch_leverage_returns_confirmed_account_rails_in_wrapper_json_shape() {
    let (mut e, node, reads, _) = account_support::bootstrap();
    account_support::answer(&mut e, reads);
    account_support::message(
        &mut e,
        node,
        account_support::NOW + 10.0,
        r#"{"channel":"activeAssetData","data":{"coin":"1","leverage":{"mode":"hedge","type":"isolated","long_value":5,"short_value":8}}}"#,
    );
    e.drain_plain().for_each(drop);
    e.handle(
        account_support::NOW + 20.0,
        Event::Command(Command::FetchLeverage {
            command: 91,
            symbol: "BTC-USDC".into(),
        }),
    );
    let result = e
        .drain_plain()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandDone {
                command: 91,
                result,
            }) => Some(result),
            _ => None,
        })
        .unwrap();
    let rails: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(
        rails,
        json!({"buyLeverage":5.0,"sellLeverage":8.0,"marginType":"isolated"})
    );
    assert_eq!(e.store().positions().len(), 1);
}

#[test]
fn caller_id_preflight_preserves_shared_shape_duplicate_and_split_errors() {
    let cases = [
        (
            vec![opts(
                json!({"symbol":"BTC-USDC","type":"limit","side":"buy","amount":0.01,"price":50000,"stopLoss":45000,"takeProfit":55000,"clientOrderId":"bracket"}),
            )],
            "TxFlow clientOrderId cannot be honored for this order shape (type=limit +stopLoss +takeProfit); caller client order IDs are supported only on plain Limit/Market orders",
        ),
        (
            vec![limit("duplicate"), limit("duplicate")],
            "TxFlow clientOrderId duplicate is duplicated in one batch",
        ),
        (
            vec![opts(
                json!({"symbol":"BTC-USDC","type":"limit","side":"buy","amount":101,"price":50000,"clientOrderId":"oversized"}),
            )],
            "TxFlow order exceeds the market's max size for one order; a caller clientOrderId cannot span several orders",
        ),
    ];
    for (orders, expected) in cases {
        let mut e = engine();
        place(&mut e, 7, orders);
        let actions = e.drain_plain().collect::<Vec<_>>();
        assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
        assert!(actions.iter().any(|a| matches!(a,Action::Notice(Notice::CommandFailed { command: 7, error }) if error.legacy_text() == expected)), "{actions:?}");
    }
}

#[test]
fn preflight_refusals_are_never_sent() {
    let mut e = engine();
    place(&mut e, 7, vec![limit("same-id")]);
    let _r = write(&mut e);
    place(&mut e, 8, vec![limit("same-id")]);
    let [error] = failures(&mut e).try_into().unwrap();
    assert!(error.message.contains("Duplicate"));
    assert_eq!(error.outcome, Some(Outcome::NotSent));
}

#[test]
fn a_single_action_error_status_is_a_rejection() {
    let mut e = engine();
    place(&mut e, 7, vec![limit("rejected")]);
    let r = write(&mut e);
    ack(
        &mut e,
        &r,
        200,
        r#"{"status":"ok","confirm":"executed","code":0,"data":{"type":"PlaceOrder","data":{"statuses":[{"error":"Insufficient margin"}]}}}"#,
    );
    let [error] = failures(&mut e).try_into().unwrap();
    assert_eq!(error.legacy_text(), "Insufficient margin");
    assert_eq!(error.outcome, Some(Outcome::Rejected));
}

#[test]
fn separate_engines_with_the_same_signer_cannot_reuse_action_nonces() {
    let mut a = engine();
    let mut b = engine();
    place(&mut a, 901, vec![limit("same-engine-id")]);
    place(&mut b, 901, vec![limit("same-engine-id")]);
    let first: Value = serde_json::from_str(write(&mut a).body.as_deref().unwrap()).unwrap();
    let first = first["nonce"].as_u64().unwrap();
    let second: Value = serde_json::from_str(write(&mut b).body.as_deref().unwrap()).unwrap();
    let second = second["nonce"].as_u64().unwrap();
    assert!(second > first);
}

// A nuke must not leave a stop, and one stop must not keep the rest open.
#[test]
fn cancel_all_sends_stops_with_the_rest() {
    use safe_cex_engine::model::{Order, OrderSide, OrderStatus};
    let mut e = engine();
    let symbol = limit("x").symbol;
    let row = |id: &str, kind| Order {
        id: id.into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: symbol.clone(),
        kind,
        side: OrderSide::Sell,
        price: 100.0,
        amount: 1.0,
        filled: 0.0,
        remaining: 1.0,
        reduce_only: true,
        close: None,
        client_order_id: None,
        time_in_force: None,
        last_update: 0.0,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    };
    e.store_mut().set_orders(vec![
        row("11", OrderType::Limit),
        row("22", OrderType::StopLoss),
    ]);
    e.handle(
        1000.0,
        Event::Command(Command::CancelSymbolOrders {
            command: 9,
            symbol: symbol.clone(),
        }),
    );
    let body = write(&mut e).body.unwrap();
    assert!(body.contains("11") && body.contains("22"), "{body}");
}

#[test]
fn unapproved_revoked_or_expired_agent_cannot_release_an_exchange_write() {
    let mut e = engine();
    place(&mut e, 771, vec![limit("not-approved")]);
    let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW + 100.0);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
    );
    let authorization = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r)
                if r.body
                    .as_deref()
                    .is_some_and(|body| body.contains("approvedAgents")) =>
            {
                Some(r)
            }
            _ => None,
        })
        .expect("read current approval before any signing");
    let owner =
        serde_json::from_str::<Value>(authorization.body.as_deref().unwrap()).unwrap()["user"]
            .clone();
    let absent = json!({"success":true,"code":0,"data":{"user":owner,"agents":[]}}).to_string();
    ack(&mut e, authorization, 200, &absent);
    let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW + 100.0);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
    );
    assert!(actions.iter().any(
        |a| matches!(a, Action::Notice(Notice::CommandFailed { command: 771, error })
        if error.kind == Some(safe_cex_engine::ErrorKind::AuthInvalid))
    ));
}

#[test]
fn authorization_read_failures_are_recoverable_without_releasing_a_write() {
    use safe_cex_engine::ErrorKind;
    for (status, body, expected) in [
        (None, "connection reset", ErrorKind::Network),
        // Managed HTTP delivers a non-success read through HttpFailed.
        (Some(503), "unavailable", ErrorKind::Network),
        (Some(200), "malformed", ErrorKind::VenueUnavailable),
        (
            Some(200),
            r#"{"success":true,"code":0,"data":{"user":"0x1111111111111111111111111111111111111111","agents":[]}}"#,
            ErrorKind::VenueUnavailable,
        ),
    ] {
        let mut e = engine();
        place(&mut e, 881, vec![limit("authorization-read")]);
        let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW + 100.0);
        let authorization = actions
            .iter()
            .find_map(|action| match action {
                Action::Http(r)
                    if r.body
                        .as_deref()
                        .is_some_and(|body| body.contains("approvedAgents")) =>
                {
                    Some(r)
                }
                _ => None,
            })
            .expect("authorization is checked before signing");
        if let Some(status) = status {
            ack(&mut e, authorization, status, body);
        } else {
            e.handle(
                NOW + 100.0,
                Event::HttpFailed {
                    request: authorization.id,
                    error: body,
                },
            );
        }
        let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW + 100.0);
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
        );
        let error = actions
            .iter()
            .find_map(|a| match a {
                Action::Notice(Notice::CommandFailed {
                    command: 881,
                    error,
                }) => Some(error),
                _ => None,
            })
            .expect("read failure terminates this attempt without an order");
        assert_eq!(error.kind, Some(expected), "{status:?}");
        assert_eq!(error.outcome, Some(Outcome::NotSent));
        place(&mut e, 882, vec![limit("fresh-after-read-failure")]);
        assert!(write(&mut e).url.ends_with("/exchange"));
    }
}

#[test]
fn uncertain_second_batch_retains_exactly_the_first_batches_native_ids() {
    let mut e = engine();
    let ids = (0..51).map(|i| format!("partial-{i}")).collect::<Vec<_>>();
    place(&mut e, 74, ids.iter().map(|id| limit(id)).collect());
    let first = write(&mut e);
    ack(
        &mut e,
        &first,
        200,
        r#"{"status":"ok","confirm":"executed","code":0,"data":{"type":"PlaceOrder","data":{"statuses":["success"]}}}"#,
    );
    let read = e
        .drain_plain()
        .find_map(|a| match a {
            Action::Http(r) if account_support::kind(&r) == "frontendOpenOrders" => Some(r),
            _ => None,
        })
        .unwrap();
    let rows = (0..50)
        .rev()
        .map(|i| {
            json!({"asset":1,"oid":10000+i,"side":"B","orderType":"Limit",
        "limitPx":"50000","origSz":"0.01","sz":"0.01","timestamp":NOW,"cloid":ids[i],
        "state":"Open","tif":"GTC","children":null})
        })
        .collect::<Vec<_>>();
    let now = NOW + 1000.;
    account_support::reply_at(
        &mut e,
        &read,
        now,
        200,
        &json!({"success":true,"code":0,"data":rows}).to_string(),
    );
    let second = signer::prepared_actions(&mut e, now)
        .into_iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => Some(r),
            _ => None,
        })
        .expect("second physical batch after exact native proof");
    e.handle(
        now,
        Event::HttpFailed {
            request: second.id,
            error: "lost second batch",
        },
    );
    let observed = signer::prepared_actions(&mut e, now);
    assert!(
        !observed
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
    );
    let errors = observed
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 74, error }) => Some(error),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].outcome, Some(Outcome::Unknown));
    let expected = (0..50).map(|i| (10000 + i).to_string()).collect::<Vec<_>>();
    assert_eq!(errors[0].partial.as_ref().unwrap().order_ids, expected);
}

#[test]
fn a_refused_write_signature_is_not_sent_and_reports_no_unknown() {
    let provider = signer::Refusable::new();
    let mut e = engine_with(Some(json!(false)), provider.clone());
    provider
        .refuse
        .store(true, std::sync::atomic::Ordering::SeqCst);
    place(&mut e, 801, vec![limit("refused-signature")]);
    let mut out: Vec<Action> = Vec::new();
    for step in 0..12 {
        let actions = signer::prepared_actions(&mut e, NOW + f64::from(step));
        if actions.is_empty() {
            break;
        }
        for action in &actions {
            if let Action::SetTimer { timer, at_ms } = action {
                e.handle(*at_ms, Event::TimerFired { timer: *timer });
            }
        }
        out.extend(actions);
    }
    let error = out
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed {
                command: 801,
                error,
            }) => Some(error.clone()),
            _ => None,
        })
        .expect("terminal failure");
    // The refusal precedes release, so nothing was sent and no Unknown exists to report.
    assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
    assert!(
        !out.iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
    );
    assert!(unknown_support::unknown_events(&out).is_empty());
}

/// Cancel all beside a placement takes what rests already, then the order that placement added, and
/// its answer is then done.
#[test]
fn a_cancel_all_beside_a_placement_takes_the_order_it_added_too() {
    let mut e = engine();
    resting_order(&mut e);
    place(&mut e, 7, vec![limit("first")]);
    let r = write(&mut e);
    let symbol = "BTC-USDC".into();
    e.handle(
        NOW,
        Event::Command(Command::CancelSymbolOrders { command: 8, symbol }),
    );
    ack(
        &mut e,
        &r,
        200,
        r#"{"status":"ok","confirm":"executed","code":0,"data":{"type":"PlaceOrder","data":{"statuses":["success"]}}}"#,
    );
    let is_read = |b: &String| b.contains("frontendOpenOrders");
    let read = (e.drain_plain())
        .find_map(|a| match a {
            Action::Http(r) if r.body.as_ref().is_some_and(is_read) => Some(r),
            _ => None,
        })
        .expect("reconciliation read");
    let order = |oid: u64, cloid: &str| json!({"asset":1,"oid":oid,"side":"B","orderType":"Limit","limitPx":"50000","origSz":"0.01","sz":"0.01","timestamp":NOW,"cloid":cloid,"state":"Open","tif":"GTC","children":null});
    let body = json!({"success":true,"code":0,"data":[order(99,"original"),order(11,"first")],"hasMore":false}).to_string();
    // Past the gap TxFlow's writes keep, which the immediate fixture cannot wait out.
    let now = NOW + 1_000.;
    account_support::reply_at(&mut e, &read, now, 200, &body);
    let out: Vec<_> = e.drain_plain().collect();
    assert!(
        out.iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 7, .. }))),
        "{out:?}"
    );
    let names = |cancel: &HttpRequest| {
        let body: Value = serde_json::from_str(cancel.body.as_ref().unwrap()).unwrap();
        let cancels = body["action"]["cancels"].as_array().unwrap().clone();
        let mut named: Vec<_> = (cancels.iter())
            .map(|own| own["o"].as_u64().unwrap())
            .collect();
        named.sort_unstable();
        named
    };
    let mut asked = Vec::new();
    let (mut out, mut now) = (out, now);
    for _ in 0..2 {
        let cancel = (out.into_iter())
            .find_map(|a| match a {
                Action::Http(r) if r.url.ends_with("/exchange") => Some(r),
                _ => None,
            })
            .expect("a cancel");
        asked.push(names(&cancel));
        now += 1_000.;
        account_support::reply_at(
            &mut e,
            &cancel,
            now,
            200,
            r#"{"status":"ok","confirm":"executed","code":0,"data":{"type":"CancelOrder","data":{"statuses":["success"]}}}"#,
        );
        out = e.drain_plain().collect();
    }
    // The order that rested goes first, and never again, though its row is still listed.
    assert!(e.store().order("99").is_some());
    assert_eq!(asked, [vec![99], vec![11]]);
    assert!(
        out.iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 8, .. }))),
        "{out:?}"
    );
}

mod several_cancelled {
    //! TEAL-1306: a cancel of several orders sends every cancel it can and answers for each order.
    use super::*;
    use safe_cex_engine::test_support::{cancel_several, rest_orders};

    const IDS: [&str; 3] = ["9001000001", "9001000002", "9001000003"];
    const MISSING: &str = "9001000009";

    /// Each cancel is accepted but that of `refused`.
    fn answer(r: &safe_cex_engine::HttpRequest, refused: &str) -> Option<String> {
        let body: Value = serde_json::from_str(r.body.as_deref()?).ok()?;
        if body["type"] == "approvedAgents" {
            return Some(json!({"success":true,"code":0,"data":{"user":body["user"],"agents":[
                {"agentAddress":"0xe239cdc5fbe977a8a141b72194d3cf8c41bc5bc6","agentName":"fixture"}]}}).to_string());
        }
        let ids: Vec<String> = (body["action"]["cancels"].as_array()?.iter())
            .map(|own| own["o"].to_string())
            .collect();
        // One answer for all of them: with a refused one among them, none is cancelled.
        let status = match ids.iter().any(|id| id == refused) {
            true => json!({"error":"no"}),
            false => json!("success"),
        };
        Some(json!({"status":"ok","confirm":"executed","code":0,"data":{"type":"CancelOrder","data":{"statuses":[status]}}}).to_string())
    }

    #[test]
    fn a_missing_order_in_any_place_blocks_no_other() {
        for at in 0..=3 {
            let mut e = engine();
            rest_orders(&mut e, "BTC-USDC", &IDS);
            let mut ids = IDS.to_vec();
            ids.insert(at, MISSING);
            let run = cancel_several(&mut e, NOW, &ids, |r| answer(r, ""));
            run.reaches(&IDS, MISSING);
            let mut expected = ["applied"; 4];
            expected[at] = "notSent";
            run.gives(&expected);
        }
    }

    #[test]
    fn a_refused_cancel_in_any_place_stops_no_other() {
        for at in 0..3 {
            let mut e = engine();
            rest_orders(&mut e, "BTC-USDC", &IDS);
            let run = cancel_several(&mut e, NOW, &IDS, |r| answer(r, IDS[at]));
            run.reaches(&IDS, MISSING);
            let mut expected = ["applied"; 3];
            expected[at] = "notSent";
            run.gives(&expected);
        }
    }
}
