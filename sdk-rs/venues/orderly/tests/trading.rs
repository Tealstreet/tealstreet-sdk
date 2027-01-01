// Rule 5 (Sam, 2026-11-20): display pins move; outcome and no-resend assertions stay.
mod support;
use safe_cex_engine::model::{BybitBbo, PlaceOrderOpts};
use safe_cex_engine::{Action, Command, Event, Notice, Outcome};
use support::*;
fn place(e: &mut Driver, command: u32, json: &str) {
    let orders: Vec<PlaceOrderOpts> = serde_json::from_str(json).unwrap();
    e.handle(
        2000.0,
        Event::Command(Command::PlaceOrders { command, orders }),
    );
}

fn done(out: Vec<Action>, id: u32) -> Result<String, String> {
    out.into_iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandDone { command, result }) => {
                (command == id).then_some(Ok(result))
            }
            Action::Notice(Notice::CommandFailed { command, error }) => {
                (command == id).then(|| Err(error.legacy_text()))
            }
            _ => None,
        })
        .expect("command completion")
}

/// TEAL-936: what tells a position's own stop from an entry's, since both name a parent.
const STANDALONE: Option<safe_cex_engine::model::StopScope> =
    Some(safe_cex_engine::model::StopScope::Standalone);
fn stop_scope(e: &Driver, id: &str) -> Option<safe_cex_engine::model::StopScope> {
    let order = e.store().order(id).unwrap();
    order.extra.as_ref().and_then(|extra| extra.stop_scope)
}
fn body(r: &safe_cex_engine::HttpRequest) -> serde_json::Value {
    serde_json::from_str(r.body.as_deref().unwrap()).unwrap()
}
const ALGO: &str = r#"[{"algo_order_id":100,"root_algo_order_id":100,"symbol":"PERP_BTC_USDC","algo_type":"POSITIONAL_TP_SL","algo_status":"NEW","margin_mode":"CROSS","child_orders":[{"algo_order_id":101,"root_algo_order_id":100,"algo_type":"STOP_LOSS","side":"SELL","algo_status":"NEW","trigger_price":49000,"type":"CLOSE_POSITION","reduce_only":true,"quantity":0},{"algo_order_id":102,"root_algo_order_id":100,"algo_type":"TAKE_PROFIT","side":"SELL","algo_status":"NEW","trigger_price":55000,"type":"CLOSE_POSITION","reduce_only":true,"quantity":0}]}]"#;

#[test]
fn receipts_report_actual_caller_id_before_write_and_preserve_absence() {
    for supplied in [false, true] {
        let (mut e, _) = ready();
        actions(&mut e);
        let mut order: PlaceOrderOpts = serde_json::from_str(
            r#"{"symbol":"BTCUSDC","type":"limit","side":"buy","amount":1,"price":50000}"#,
        )
        .unwrap();
        order.client_order_id = supplied.then(|| "caller-opaque-9007199254740995".into());
        e.handle(
            2000.0,
            Event::Command(Command::PlaceOrders {
                command: 71,
                orders: vec![order],
            }),
        );
        let out = actions(&mut e);
        let http = out
            .iter()
            .position(|a| matches!(a, Action::Http(_)))
            .unwrap();
        let receipts: Vec<_> = out
            .iter()
            .enumerate()
            .filter_map(|(i, action)| {
                if let Action::Notice(Notice::CommandProgress {
                    command: 71,
                    receipts,
                }) = action
                {
                    assert!(i < http);
                    Some(receipts)
                } else {
                    None
                }
            })
            .flatten()
            .collect();
        let Action::Http(request) = &out[http] else {
            unreachable!()
        };
        let payload = body(request);
        if supplied {
            assert_eq!(receipts.len(), 1);
            assert_eq!(receipts[0].symbol, "BTCUSDC");
            assert_eq!(
                receipts[0].kind,
                safe_cex_engine::OrderIdentityKind::ClientOrderId
            );
            assert_eq!(payload["client_order_id"], receipts[0].identity);
        } else {
            assert!(receipts.is_empty());
            assert!(payload.get("client_order_id").is_none());
        }
    }
}

#[test]
fn caller_id_is_exact_and_documented_tif_is_native() {
    let (mut e, _) = ready();
    requests(&mut e);
    place(
        &mut e,
        1,
        r#"[{"symbol":"BTCUSDC","type":"limit","side":"buy","amount":1,"price":50000,"clientOrderId":"caller-unchanged","timeInForce":"PostOnly"}]"#,
    );
    let r = requests(&mut e).pop().unwrap();
    let payload = body(&r);
    assert_eq!(payload["client_order_id"], "caller-unchanged");
    assert_eq!(payload["order_type"], "POST_ONLY");
    assert_eq!(payload["order_tag"], "TEALSTREET");
    assert_eq!(payload["margin_mode"], "CROSS");
    reply(
        &mut e,
        &r,
        200,
        r#"{"success":true,"data":{"order_id":9007199254740995}}"#,
    );
    assert_eq!(done(actions(&mut e), 1).unwrap(), r#"["9007199254740995"]"#);
}

#[test]
fn full_batch_fails_before_any_write_for_invalid_later_id_and_bracket_source() {
    let (mut e, _) = ready();
    requests(&mut e);
    for json in [
        r#"[{"symbol":"BTCUSDC","type":"market","side":"buy","amount":1},{"symbol":"BTCUSDC","type":"limit","side":"buy","amount":1,"price":50000,"clientOrderId":"-bad"}]"#,
        r#"[{"symbol":"BTCUSDC","type":"market","side":"buy","amount":1,"stopLoss":49000,"slTriggerType":"last_price"}]"#,
        r#"[{"symbol":"BTCUSDC","type":"market","side":"buy","amount":1,"clientOrderId":"same"},{"symbol":"BTCUSDC","type":"market","side":"buy","amount":1,"clientOrderId":"same"}]"#,
    ] {
        place(&mut e, 10, json);
        let out = actions(&mut e);
        assert!(!out.iter().any(|a| matches!(a, Action::Http(_))));
        assert!(done(out, 10).is_err());
    }
}

fn rejects_bybit_control_without_batch_effects(bad: PlaceOrderOpts) {
    for busy in [false, true] {
        let (mut e, _) = ready();
        requests(&mut e);
        let good: PlaceOrderOpts = serde_json::from_str(
            r#"{"symbol":"BTCUSDC","type":"limit","side":"buy","amount":1,"price":50000}"#,
        )
        .unwrap();
        if busy {
            e.handle(
                2000.0,
                Event::Command(Command::PlaceOrders {
                    command: 1,
                    orders: vec![good.clone()],
                }),
            );
            assert_eq!(
                requests(&mut e).len(),
                1,
                "valid order must reach native HTTP"
            );
        }
        let before = e.snapshot_frame(2000.0).to_vec();
        e.take_frame(2000.0);
        e.handle(
            2000.0,
            Event::Command(Command::PlaceOrders {
                command: 10,
                orders: vec![good, bad.clone()],
            }),
        );
        let out = actions(&mut e);
        assert!(
            out.iter().all(|action| matches!(
                action,
                Action::Notice(Notice::CommandFailed { command: 10, error })
                    if error.message.contains("Bybit BBO and TickSize controls")
                        && error.outcome == Some(safe_cex_engine::Outcome::NotSent)
            )),
            "unexpected batch effects (busy={busy}): {out:?}"
        );
        assert_eq!(
            out.len(),
            1,
            "batch must reject immediately and exactly once"
        );
        assert_eq!(e.snapshot_frame(2000.0), before);
        assert!(
            e.take_frame(2000.0).is_none(),
            "rejection dirtied the store"
        );
    }
}

#[test]
fn bybit_bbo_on_later_batch_item_rejects_before_any_read_write_or_mutation() {
    let mut bad: PlaceOrderOpts = serde_json::from_str(
        r#"{"symbol":"BTCUSDC","type":"limit","side":"buy","amount":1,"price":50000}"#,
    )
    .unwrap();
    bad.bybit_bbo = Some(BybitBbo {
        side_type: "Queue".into(),
        level: 1.0,
    });
    rejects_bybit_control_without_batch_effects(bad);
}

#[test]
fn bybit_ticks_on_later_batch_item_reject_before_any_read_write_or_mutation() {
    for ticks in [0.0, 1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut bad: PlaceOrderOpts = serde_json::from_str(
            r#"{"symbol":"BTCUSDC","type":"limit","side":"buy","amount":1,"price":50000}"#,
        )
        .unwrap();
        bad.bybit_slippage_tolerance_ticks = Some(ticks);
        rejects_bybit_control_without_batch_effects(bad);
    }
}

#[test]
fn split_quantities_add_up_and_report_partial_acceptance() {
    // TS: packages/safe-cex/src/__tests__/reference/orderly/orderly.exchange.ts:1073-1082.
    let (mut e, _) = ready();
    requests(&mut e);
    place(
        &mut e,
        1,
        r#"[{"symbol":"BTCUSDC","type":"market","side":"buy","amount":41}]"#,
    );
    let r = requests(&mut e).pop().unwrap();
    assert_eq!(body(&r)["order_quantity"], 13.334);
    reply(
        &mut e,
        &r,
        200,
        r#"{"success":true,"data":{"order_id":41}}"#,
    );
    let r = requests(&mut e).pop().unwrap();
    assert_eq!(body(&r)["order_quantity"], 13.333);
    e.handle(
        2000.0,
        Event::HttpFailed {
            request: r.id,
            error: "response lost",
        },
    );
    let error = done(actions(&mut e), 1).unwrap_err();
    assert!(error.contains("partialOrderIds"));
    assert!(error.contains("41"));
    assert!(
        requests(&mut e)
            .iter()
            .all(|r| r.method == safe_cex_engine::Method::Get)
    );
}

#[test]
fn brackets_follow_entry_and_accept_documented_root_id_shape() {
    let (mut e, s) = ready();
    requests(&mut e);
    place(
        &mut e,
        1,
        r#"[{"symbol":"BTCUSDC","type":"market","side":"buy","amount":1,"stopLoss":49000,"takeProfit":55000}]"#,
    );
    let r = requests(&mut e).pop().unwrap();
    assert!(r.url.ends_with("/v1/order"));
    reply(
        &mut e,
        &r,
        200,
        r#"{"success":true,"data":{"order_id":50}}"#,
    );
    let r = requests(&mut e).pop().unwrap();
    let b = body(&r);
    assert_eq!(b["child_orders"][0]["side"], "SELL");
    assert_eq!(b["child_orders"].as_array().unwrap().len(), 2);
    assert!(b.get("brokerId").is_some());
    reply(
        &mut e,
        &r,
        200,
        r#"{"success":true,"data":{"order_id":51}}"#,
    );
    ws(
        &mut e,
        s,
        r#"{"topic":"algoexecutionreportv2","ts":3000,"data":{"algoOrderId":510,"rootAlgoOrderId":51,"symbol":"PERP_BTC_USDC","algoType":"STOP_LOSS","algoStatus":"NEW","triggerPrice":49000,"side":"SELL","quantity":0,"seq":1}}"#,
    );
    assert!(
        !actions(&mut e)
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 1, .. })))
    );
    ws(
        &mut e,
        s,
        r#"{"topic":"algoexecutionreportv2","ts":3001,"data":{"algoOrderId":511,"rootAlgoOrderId":51,"symbol":"PERP_BTC_USDC","algoType":"TAKE_PROFIT","algoStatus":"NEW","triggerPrice":55000,"side":"SELL","quantity":0,"seq":2}}"#,
    );
    assert_eq!(done(actions(&mut e), 1).unwrap(), r#"["50","51"]"#);
}

#[test]
fn replacing_one_stop_preserves_opposite_sibling_once_after_confirmed_cancel() {
    // Amount 0 is Auto SL's whole-position stop (TEAL-956); it rebuilds the pair the same way.
    for amount in [1, 0] {
        let (mut e, s) = ready_with(ORDER, ALGO, POSITIONS);
        requests(&mut e);
        place(
            &mut e,
            1,
            &format!(
                r#"[{{"symbol":"BTCUSDC","type":"stop_market","side":"sell","amount":{amount},"price":48000}}]"#
            ),
        );
        let r = requests(&mut e).pop().unwrap();
        assert_eq!(r.method, safe_cex_engine::Method::Delete);
        assert!(r.url.contains("/v1/algo/order?order_id=100"));
        reply(
            &mut e,
            &r,
            200,
            r#"{"success":true,"data":{"status":"CANCEL_SENT"}}"#,
        );
        assert!(
            !requests(&mut e)
                .iter()
                .any(|r| r.method == safe_cex_engine::Method::Post)
        );
        ws(
            &mut e,
            s,
            r#"{"topic":"algoexecutionreportv2","ts":3000,"data":{"algoOrderId":100,"rootAlgoOrderId":100,"symbol":"PERP_BTC_USDC","algoType":"POSITIONAL_TP_SL","algoStatus":"CANCELLED","seq":5}}"#,
        );
        let writes: Vec<_> = requests(&mut e)
            .into_iter()
            .filter(|r| r.method == safe_cex_engine::Method::Post)
            .collect();
        assert_eq!(writes.len(), 1);
        let b = body(&writes[0]);
        assert_eq!(b["child_orders"][0]["trigger_price"], "48000");
        assert_eq!(b["child_orders"][1]["trigger_price"], "55000");
    }
}

#[test]
fn cancelling_both_children_sends_one_parent_delete_and_never_repairs() {
    let (mut e, _) = ready_with(ORDER, ALGO, POSITIONS);
    requests(&mut e);
    e.handle(
        2000.0,
        Event::Command(Command::CancelOrders {
            command: 1,
            ids: vec!["101".into(), "102".into()],
        }),
    );
    let all = requests(&mut e);
    assert_eq!(all.len(), 1);
    reply(
        &mut e,
        &all[0],
        200,
        r#"{"success":true,"data":{"status":"CANCEL_SENT"}}"#,
    );
    assert!(done(actions(&mut e), 1).is_ok());
    assert!(requests(&mut e).is_empty());
}

#[test]
fn bulk_cancel_attempts_both_families_after_a_failure() {
    let (mut e, _) = ready_with(ORDER, ALGO, POSITIONS);
    requests(&mut e);
    e.handle(
        2000.0,
        Event::Command(Command::CancelSymbolOrders {
            command: 1,
            symbol: "BTCUSDC".into(),
        }),
    );
    let r = requests(&mut e).pop().unwrap();
    assert!(r.url.contains("/v1/orders?"));
    reply(
        &mut e,
        &r,
        503,
        r#"{"success":false,"message":"unavailable"}"#,
    );
    let out = actions(&mut e);
    assert!(out.iter().any(|a| matches!(a, Action::Http(r) if r.method == safe_cex_engine::Method::Get && r.url.contains("orders?status=INCOMPLETE"))));
    let r = out
        .into_iter()
        .find_map(|a| match a {
            Action::Http(r) if r.method == safe_cex_engine::Method::Delete => Some(r),
            _ => None,
        })
        .unwrap();
    assert!(r.url.contains("/v1/algo/orders?"));
    reply(
        &mut e,
        &r,
        200,
        r#"{"success":true,"data":{"status":"CANCEL_ALL_SENT"}}"#,
    );
    assert!(done(actions(&mut e), 1).is_err());
}

#[test]
fn strict_native_amend_preserves_identity_and_never_replaces() {
    let (mut e, _) = ready();
    requests(&mut e);
    e.handle(
        2000.0,
        Event::Command(Command::AmendOrder {
            command: 1,
            id: "9007199254740993".into(),
            price: Some(50001.0),
            amount: None,
        }),
    );
    let r = requests(&mut e).pop().unwrap();
    assert_eq!(r.method, safe_cex_engine::Method::Put);
    let b = body(&r);
    assert_eq!(b["order_id"], "9007199254740993");
    assert_eq!(b["order_price"], 50001.0);
    assert!(b.get("client_order_id").is_none());
    reply(
        &mut e,
        &r,
        200,
        r#"{"success":true,"data":{"status":"EDIT_SENT"}}"#,
    );
    assert_eq!(done(actions(&mut e), 1).unwrap(), r#"["9007199254740993"]"#);
    e.handle(
        2000.0,
        Event::Command(Command::AmendOrder {
            command: 2,
            id: "9007199254740993".into(),
            price: Some(50002.0),
            amount: None,
        }),
    );
    assert!(done(actions(&mut e), 2).is_err());
}

#[test]
fn margin_selector_keeps_existing_positions_and_targets_symbol_leverage() {
    let (mut e, _) = ready();
    requests(&mut e);
    e.handle(
        2000.0,
        Event::Command(Command::SetMarginType {
            command: 1,
            symbol: "BTCUSDC".into(),
            isolated: true,
        }),
    );
    let r = requests(&mut e).pop().unwrap();
    reply(&mut e, &r, 200, r#"{"success":true}"#);
    assert!(done(actions(&mut e), 1).is_ok());
    assert_eq!(e.store().positions().len(), 2);
    e.handle(
        2000.0,
        Event::Command(Command::SetLeverage {
            command: 2,
            symbol: "BTCUSDC".into(),
            leverage: 1000.0,
            side: None,
        }),
    );
    let r = requests(&mut e).pop().unwrap();
    assert_eq!(body(&r)["margin_mode"], "ISOLATED");
    assert_eq!(body(&r)["leverage"], 100.0);
    reply(&mut e, &r, 200, r#"{"success":true}"#);
    assert!(done(actions(&mut e), 2).is_ok());
    assert_eq!(
        e.store()
            .positions()
            .iter()
            .find(|p| p.id == "BTCUSDC")
            .unwrap()
            .leverage,
        10.0
    );
    assert_eq!(
        e.store()
            .positions()
            .iter()
            .find(|p| p.id == "BTCUSDC:isolated")
            .unwrap()
            .leverage,
        100.0
    );
}

#[test]
fn queued_second_stop_waits_for_first_pair_then_cancels_it_before_replacement() {
    let (mut e, s) = ready();
    requests(&mut e);
    place(
        &mut e,
        1,
        r#"[{"symbol":"BTCUSDC","type":"stop_market","side":"sell","amount":1,"price":49000}]"#,
    );
    let first = requests(&mut e).pop().unwrap();
    place(
        &mut e,
        2,
        r#"[{"symbol":"BTCUSDC","type":"stop_market","side":"sell","amount":1,"price":48000}]"#,
    );
    assert!(requests(&mut e).is_empty());
    reply(
        &mut e,
        &first,
        200,
        r#"{"success":true,"data":{"order_id":100}}"#,
    );
    assert!(
        !requests(&mut e)
            .iter()
            .any(|r| r.method == safe_cex_engine::Method::Post)
    );
    ws(
        &mut e,
        s,
        r#"{"topic":"algoexecutionreportv2","ts":3000,"data":{"algoOrderId":101,"rootAlgoOrderId":100,"symbol":"PERP_BTC_USDC","algoType":"STOP_LOSS","algoStatus":"NEW","side":"SELL","triggerPrice":49000,"quantity":0,"seq":1}}"#,
    );
    assert_eq!(stop_scope(&e, "101"), STANDALONE);
    let out = actions(&mut e);
    assert!(out.iter().any(|a| matches!(
        a,
        Action::Notice(Notice::CommandDone {
            command: 1,
            result: _
        })
    )));
    let writes: Vec<_> = out
        .into_iter()
        .filter_map(|a| {
            if let Action::Http(r) = a {
                Some(r)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].method, safe_cex_engine::Method::Delete);
    assert!(writes[0].url.contains("order_id=100"));
}

#[test]
fn duplicate_bracket_scopes_and_ambiguous_id_lengths_reject_before_writes() {
    let (mut e, _) = ready();
    requests(&mut e);
    place(
        &mut e,
        1,
        r#"[{"symbol":"BTCUSDC","type":"market","side":"buy","amount":1,"stopLoss":49000},{"symbol":"BTCUSDC","type":"market","side":"buy","amount":1,"takeProfit":55000}]"#,
    );
    let out = actions(&mut e);
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(done(out, 1).is_err());
    place(
        &mut e,
        2,
        &format!(
            r#"[{{"symbol":"BTCUSDC","type":"market","side":"buy","amount":1,"clientOrderId":"{}"}}]"#,
            "😀".repeat(19)
        ),
    );
    let out = actions(&mut e);
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(done(out, 2).is_err());
}

#[test]
fn global_cross_leverage_is_clamped_for_each_symbol() {
    let (mut e, _) = ready();
    requests(&mut e);
    e.handle(
        2000.0,
        Event::Command(Command::SetLeverage {
            command: 1,
            symbol: String::new(),
            leverage: 100.0,
            side: None,
        }),
    );
    let r = requests(&mut e).pop().unwrap();
    reply(&mut e, &r, 200, r#"{"success":true}"#);
    assert!(done(actions(&mut e), 1).is_ok());
    assert_eq!(e.store().setting("BTCUSDC").unwrap().leverage, 100.0);
    assert_eq!(e.store().setting("ETHUSDC").unwrap().leverage, 20.0);
    e.handle(
        2000.0,
        Event::Command(Command::SetMarginType {
            command: 2,
            symbol: "ETHUSDC".into(),
            isolated: false,
        }),
    );
    let r = requests(&mut e).pop().unwrap();
    reply(&mut e, &r, 200, r#"{"success":true}"#);
    assert!(done(actions(&mut e), 2).is_ok());
    assert_eq!(e.store().setting("ETHUSDC").unwrap().leverage, 50.0);
}

#[test]
fn bulk_cancel_preempts_unconfirmed_pair_and_discards_queued_placements() {
    let (mut e, _) = ready();
    requests(&mut e);
    place(
        &mut e,
        1,
        r#"[{"symbol":"BTCUSDC","type":"stop_market","side":"sell","amount":1,"price":49000}]"#,
    );
    let r = requests(&mut e).pop().unwrap();
    reply(
        &mut e,
        &r,
        200,
        r#"{"success":true,"data":{"order_id":100}}"#,
    );
    actions(&mut e);
    place(
        &mut e,
        2,
        r#"[{"symbol":"BTCUSDC","type":"market","side":"buy","amount":1}]"#,
    );
    e.handle(
        2000.0,
        Event::Command(Command::CancelSymbolOrders {
            command: 3,
            symbol: "BTCUSDC".into(),
        }),
    );
    let out = actions(&mut e);
    assert!(done(out.clone(), 2).is_err());
    let writes: Vec<_> = out
        .into_iter()
        .filter_map(|a| {
            if let Action::Http(r) = a {
                Some(r)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].method, safe_cex_engine::Method::Delete);
    reply(
        &mut e,
        &writes[0],
        200,
        r#"{"success":true,"data":{"status":"CANCEL_ALL_SENT"}}"#,
    );
    let r = requests(&mut e).pop().unwrap();
    reply(
        &mut e,
        &r,
        200,
        r#"{"success":true,"data":{"status":"CANCEL_ALL_SENT"}}"#,
    );
    assert!(done(actions(&mut e), 3).is_ok());
    place(
        &mut e,
        4,
        r#"[{"symbol":"BTCUSDC","type":"stop_market","side":"sell","amount":1,"price":48000}]"#,
    );
    let out = actions(&mut e);
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(done(out, 4).is_err());
}

#[test]
fn delayed_placement_ack_cannot_resurrect_a_terminal_order_after_snapshot_pruning() {
    let (mut e, s) = ready();
    for r in requests(&mut e) {
        reply(&mut e, &r, 503, r#"{"success":false,"message":"busy"}"#);
    }
    actions(&mut e);
    place(
        &mut e,
        1,
        r#"[{"symbol":"BTCUSDC","type":"limit","side":"buy","amount":1,"price":50000}]"#,
    );
    let placed = requests(&mut e).pop().unwrap();
    ws(
        &mut e,
        s,
        r#"{"topic":"executionreport","ts":3000,"data":{"orderId":555,"symbol":"PERP_BTC_USDC","type":"LIMIT","side":"BUY","status":"FILLED","price":50000,"quantity":1,"totalExecutedQuantity":1,"executedQuantity":1,"executedPrice":50000,"tradeId":555,"seq":1}}"#,
    );
    e.handle(
        3000.0,
        Event::WsClosed {
            socket: s,
            code: 1006,
        },
    );
    let timer = actions(&mut e)
        .into_iter()
        .find_map(|a| {
            if let Action::SetTimer { timer, .. } = a {
                Some(timer)
            } else {
                None
            }
        })
        .unwrap();
    e.handle(4000.0, Event::TimerFired { timer });
    let socket = actions(&mut e)
        .into_iter()
        .find_map(|a| {
            if let Action::WsConnect { socket, .. } = a {
                Some(socket)
            } else {
                None
            }
        })
        .unwrap();
    e.handle(4000.0, Event::WsOpened { socket });
    actions(&mut e);
    ws(&mut e, socket, r#"{"event":"auth","success":true}"#);
    for r in requests(&mut e) {
        if r.url.contains("/v1/orders?") {
            reply(
                &mut e,
                &r,
                200,
                r#"{"success":true,"data":{"rows":[],"meta":{"total":0}}}"#,
            );
        }
    }
    assert!(!e.store().orders().iter().any(|o| o.id == "555"));
    reply(
        &mut e,
        &placed,
        200,
        r#"{"success":true,"data":{"order_id":555}}"#,
    );
    assert!(!e.store().orders().iter().any(|o| o.id == "555"));
    assert!(done(actions(&mut e), 1).is_ok());
}

#[test]
fn lost_pair_response_blocks_queued_protection_until_fresh_reconciliation() {
    let (mut e, socket) = ready();
    let held = requests(&mut e);
    let stop =
        r#"[{"symbol":"BTCUSDC","type":"stop_market","side":"sell","amount":1,"price":49000}]"#;
    place(&mut e, 1, stop);
    let r = requests(&mut e).pop().unwrap();
    place(&mut e, 2, stop);
    e.handle(
        2000.0,
        Event::HttpFailed {
            request: r.id,
            error: "response lost",
        },
    );
    let out = actions(&mut e);
    assert!(
        !out.iter()
            .any(|a| matches!(a, Action::Http(r) if r.method == safe_cex_engine::Method::Post))
    );
    assert!(done(out.clone(), 1).is_err());
    assert!(done(out, 2).is_err());
    place(&mut e, 3, stop);
    let out = actions(&mut e);
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(done(out, 3).is_err());
    // The held pre-write read is successful but cannot establish recovery.
    for r in held {
        reply(
            &mut e,
            &r,
            200,
            r#"{"success":true,"data":{"rows":[],"meta":{"total":0}}}"#,
        );
    }
    // Even after its reconcile tick runs (O1 interim), the fence holds.
    for a in actions(&mut e) {
        if let Action::SetTimer { timer, at_ms } = a
            && at_ms <= 1000.0
        {
            e.handle(1000.0, Event::TimerFired { timer });
        }
    }
    place(&mut e, 4, stop);
    assert!(done(actions(&mut e), 4).is_err());
    e.handle(3000.0, Event::WsClosed { socket, code: 1006 });
    let timer = actions(&mut e)
        .into_iter()
        .find_map(|a| {
            if let Action::SetTimer { timer, .. } = a {
                Some(timer)
            } else {
                None
            }
        })
        .unwrap();
    e.handle(4000.0, Event::TimerFired { timer });
    let socket = actions(&mut e)
        .into_iter()
        .find_map(|a| {
            if let Action::WsConnect { socket, .. } = a {
                Some(socket)
            } else {
                None
            }
        })
        .unwrap();
    e.handle(4000.0, Event::WsOpened { socket });
    actions(&mut e);
    ws(&mut e, socket, r#"{"event":"auth","success":true}"#);
    for r in requests(&mut e) {
        if r.url.contains("/v1/algo/orders?") {
            reply(
                &mut e,
                &r,
                200,
                r#"{"success":true,"data":{"rows":[],"meta":{"total":0}}}"#,
            );
        }
    }
    // The fresh snapshot clears the fence on the next reconcile tick (O1 interim).
    for a in actions(&mut e) {
        if let Action::SetTimer { timer, at_ms } = a
            && at_ms <= 1000.0
        {
            e.handle(1000.0, Event::TimerFired { timer });
        }
    }
    place(&mut e, 5, stop);
    assert!(
        requests(&mut e)
            .iter()
            .any(|r| r.method == safe_cex_engine::Method::Post)
    );
}

#[test]
fn bulk_cancel_during_pair_post_does_not_wait_for_pair_children() {
    let (mut e, _) = ready();
    requests(&mut e);
    place(
        &mut e,
        1,
        r#"[{"symbol":"BTCUSDC","type":"stop_market","side":"sell","amount":1,"price":49000}]"#,
    );
    let pair = requests(&mut e).pop().unwrap();
    e.handle(
        2000.0,
        Event::Command(Command::CancelSymbolOrders {
            command: 2,
            symbol: "BTCUSDC".into(),
        }),
    );
    assert!(requests(&mut e).is_empty());
    reply(
        &mut e,
        &pair,
        200,
        r#"{"success":true,"data":{"order_id":100}}"#,
    );
    let out = actions(&mut e);
    assert!(
        out.iter()
            .any(|a| matches!(a, Action::Http(r) if r.method == safe_cex_engine::Method::Delete))
    );
    assert!(done(out, 1).is_err());
}

#[test]
fn finite_and_limit_protective_siblings_never_become_full_position_repairs() {
    for algos in [
        ALGO.replace("POSITIONAL_TP_SL", "TP_SL")
            .replace("CLOSE_POSITION", "MARKET")
            .replace("\"quantity\":0", "\"quantity\":0.1"),
        ALGO.replace("CLOSE_POSITION", "LIMIT")
            .replace("\"quantity\":0", "\"price\":48500,\"quantity\":0"),
    ] {
        let (mut e, _) = ready_with(ORDER, &algos, POSITIONS);
        assert!(e.store().loaded().orders);
        requests(&mut e);
        e.handle(
            2000.0,
            Event::Command(Command::CancelOrders {
                command: 1,
                ids: vec!["101".into()],
            }),
        );
        let out = actions(&mut e);
        assert!(
            !out.iter().any(|a| matches!(a, Action::Http(_))),
            "unsafe sibling repair sent a write"
        );
        assert!(done(out, 1).is_err());
    }
}

#[test]
fn bulk_cancel_supersedes_queued_child_cancellation_and_amendment() {
    let (mut e, _) = ready_with(ORDER, ALGO, POSITIONS);
    requests(&mut e);
    place(
        &mut e,
        1,
        r#"[{"symbol":"BTCUSDC","type":"market","side":"buy","amount":1}]"#,
    );
    let pending = requests(&mut e).pop().unwrap();
    e.handle(
        2000.0,
        Event::Command(Command::CancelOrders {
            command: 2,
            ids: vec!["101".into()],
        }),
    );
    e.handle(
        2000.0,
        Event::Command(Command::AmendOrder {
            command: 3,
            id: "102".into(),
            price: Some(56000.0),
            amount: None,
        }),
    );
    e.handle(
        2000.0,
        Event::Command(Command::CancelSymbolOrders {
            command: 4,
            symbol: "BTCUSDC".into(),
        }),
    );
    let out = actions(&mut e);
    for command in [2, 3] {
        assert!(
            done(out.clone(), command).is_err(),
            "queued order mutation was not superseded"
        );
        // Superseded before it was sent.
        assert_eq!(
            outcome(out.clone(), command),
            Some(Some(safe_cex_engine::Outcome::NotSent))
        );
    }
    reply(
        &mut e,
        &pending,
        200,
        r#"{"success":true,"data":{"order_id":400}}"#,
    );
    let normal = requests(&mut e).pop().unwrap();
    reply(
        &mut e,
        &normal,
        200,
        r#"{"success":true,"data":{"status":"CANCEL_ALL_SENT"}}"#,
    );
    let algo = requests(&mut e).pop().unwrap();
    reply(
        &mut e,
        &algo,
        200,
        r#"{"success":true,"data":{"status":"CANCEL_ALL_SENT"}}"#,
    );
    let out = actions(&mut e);
    assert!(done(out.clone(), 4).is_ok());
    assert!(
        !out.iter().any(|a| matches!(a, Action::Http(_))),
        "queued mutation wrote after bulk ACK"
    );
}

#[test]
fn finite_algo_whole_root_cancellation_remains_available_without_repair() {
    let algos = ALGO
        .replace("POSITIONAL_TP_SL", "TP_SL")
        .replace("CLOSE_POSITION", "MARKET")
        .replace("\"quantity\":0", "\"quantity\":0.1");
    let (mut e, _) = ready_with(ORDER, &algos, POSITIONS);
    requests(&mut e);
    e.handle(
        2000.0,
        Event::Command(Command::CancelOrders {
            command: 1,
            ids: vec!["100".into()],
        }),
    );
    let r = requests(&mut e)
        .pop()
        .expect("whole native root cancellation");
    assert_eq!(r.method, safe_cex_engine::Method::Delete);
    assert!(r.url.contains("/v1/algo/order?order_id=100&"));
    reply(
        &mut e,
        &r,
        200,
        r#"{"success":true,"data":{"status":"CANCEL_SENT"}}"#,
    );
    assert!(done(actions(&mut e), 1).is_ok());
    assert!(requests(&mut e).is_empty());
}

#[test]
fn bulk_cancel_keeps_queued_cancellation_in_an_independent_symbol() {
    let algos = ALGO
        .replace("BTC_USDC", "ETH_USDC")
        .replace("CROSS", "ISOLATED");
    let (mut e, _) = ready_with(ORDER, &algos, POSITIONS);
    requests(&mut e);
    place(
        &mut e,
        1,
        r#"[{"symbol":"BTCUSDC","type":"market","side":"buy","amount":1}]"#,
    );
    let pending = requests(&mut e).pop().unwrap();
    e.handle(
        2000.0,
        Event::Command(Command::CancelOrders {
            command: 2,
            ids: vec!["100".into()],
        }),
    );
    e.handle(
        2000.0,
        Event::Command(Command::CancelSymbolOrders {
            command: 3,
            symbol: "BTCUSDC".into(),
        }),
    );
    assert!(
        !actions(&mut e)
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 2, .. })))
    );
    reply(
        &mut e,
        &pending,
        200,
        r#"{"success":true,"data":{"order_id":400}}"#,
    );
    for _ in 0..2 {
        let r = requests(&mut e).pop().unwrap();
        assert!(r.url.contains("symbol=PERP_BTC_USDC"));
        reply(
            &mut e,
            &r,
            200,
            r#"{"success":true,"data":{"status":"CANCEL_ALL_SENT"}}"#,
        );
    }
    let out = actions(&mut e);
    assert!(done(out.clone(), 3).is_ok());
    assert!(out.iter().any(
        |a| matches!(a, Action::Http(r) if r.url.contains("order_id=100&symbol=PERP_ETH_USDC"))
    ));
}

#[test]
fn rest_proven_positional_sibling_keeps_provenance_on_a_partial_stream_update() {
    let (mut e, socket) = ready_with(ORDER, ALGO, POSITIONS);
    requests(&mut e);
    ws(
        &mut e,
        socket,
        r#"{"topic":"algoexecutionreportv2","ts":3000,"data":{"algoOrderId":102,"rootAlgoOrderId":100,"symbol":"PERP_BTC_USDC","algoType":"TAKE_PROFIT","algoStatus":"NEW","side":"SELL","triggerPrice":56000,"quantity":0,"seq":1}}"#,
    );
    actions(&mut e);
    e.handle(
        3001.0,
        Event::Command(Command::CancelOrders {
            command: 1,
            ids: vec!["101".into()],
        }),
    );
    let r = requests(&mut e)
        .pop()
        .expect("same verified child/root remains repairable");
    assert!(r.url.contains("/v1/algo/order?order_id=100&"));
}

#[test]
fn child_before_pair_ack_gets_typed_creation_provenance_without_trusting_contradictions() {
    for wire_type in ["", ",\"type\":\"LIMIT\""] {
        let (mut e, socket) = ready();
        requests(&mut e);
        place(
            &mut e,
            1,
            r#"[{"symbol":"BTCUSDC","type":"stop_market","side":"sell","amount":1,"price":49000}]"#,
        );
        let pair = requests(&mut e).pop().unwrap();
        place(
            &mut e,
            2,
            r#"[{"symbol":"BTCUSDC","type":"stop_market","side":"sell","amount":1,"price":48000}]"#,
        );
        ws(
            &mut e,
            socket,
            &format!(
                r#"{{"topic":"algoexecutionreportv2","ts":3000,"data":{{"algoOrderId":101,"rootAlgoOrderId":100,"symbol":"PERP_BTC_USDC","algoType":"STOP_LOSS","algoStatus":"NEW","side":"SELL","triggerPrice":49000,"quantity":0,"seq":1{wire_type}}}}}"#
            ),
        );
        actions(&mut e);
        reply(
            &mut e,
            &pair,
            200,
            r#"{"success":true,"data":{"order_id":100}}"#,
        );
        let out = actions(&mut e);
        assert!(done(out.clone(), 1).is_ok());
        assert_eq!(stop_scope(&e, "101"), STANDALONE);
        if wire_type.is_empty() {
            assert!(out.iter().any(|a| matches!(a, Action::Http(r) if r.method == safe_cex_engine::Method::Delete && r.url.contains("order_id=100"))));
        } else {
            assert!(done(out.clone(), 2).is_err());
            assert!(!out.iter().any(|a| matches!(a, Action::Http(_))));
        }
    }
}

#[test]
fn whole_bracket_root_cancels_live_exits_after_the_entry_fills() {
    let exits = ALGO
        .trim_start_matches('[')
        .trim_end_matches(']')
        .replace("\"root_algo_order_id\":100", "\"root_algo_order_id\":200");
    let bracket = format!(
        r#"[{{"algo_order_id":200,"root_algo_order_id":200,"symbol":"PERP_BTC_USDC","algo_type":"BRACKET","algo_status":"FILLED","side":"BUY","type":"LIMIT","price":50000,"quantity":1,"margin_mode":"CROSS","child_orders":[{exits}]}}]"#
    );
    let (mut e, _) = ready_with(ORDER, &bracket, POSITIONS);
    assert!(e.store().loaded().orders);
    let entry = e.store().orders().iter().find(|o| o.id == "200").unwrap();
    assert_eq!(entry.status, safe_cex_engine::model::OrderStatus::Closed);
    assert!(
        e.store()
            .orders()
            .iter()
            .filter(|o| ["101", "102"].contains(&o.id.as_str()))
            .all(|o| o.status == safe_cex_engine::model::OrderStatus::Open)
    );
    requests(&mut e);
    e.handle(
        3000.0,
        Event::Command(Command::CancelOrders {
            command: 1,
            ids: vec!["200".into()],
        }),
    );
    let r = requests(&mut e)
        .pop()
        .expect("live exits below filled bracket entry");
    assert!(r.url.contains("/v1/algo/order?order_id=200&"));
    assert!(
        e.store()
            .orders()
            .iter()
            .filter(|o| ["101", "102"].contains(&o.id.as_str()))
            .all(|o| o.status == safe_cex_engine::model::OrderStatus::Canceling)
    );
}

#[test]
fn omitted_stream_fields_do_not_erase_prior_type_or_margin_contradictions() {
    for contrary in [
        r#", "type":"LIMIT""#,
        r#", "type":"CLOSE_POSITION", "marginMode":"ISOLATED""#,
    ] {
        let (mut e, socket) = ready();
        requests(&mut e);
        place(
            &mut e,
            1,
            r#"[{"symbol":"BTCUSDC","type":"stop_market","side":"sell","amount":1,"price":49000}]"#,
        );
        let pair = requests(&mut e).pop().unwrap();
        reply(
            &mut e,
            &pair,
            200,
            r#"{"success":true,"data":{"order_id":100}}"#,
        );
        requests(&mut e);
        for (seq, fields) in [(1, contrary), (2, "")] {
            ws(
                &mut e,
                socket,
                &format!(
                    r#"{{"topic":"algoexecutionreportv2","ts":3000,"data":{{"algoOrderId":101,"rootAlgoOrderId":100,"symbol":"PERP_BTC_USDC","algoType":"STOP_LOSS","algoStatus":"NEW","side":"SELL","triggerPrice":49000,"quantity":0,"seq":{seq}{fields}}}}}"#
                ),
            );
            actions(&mut e);
        }
        place(
            &mut e,
            2,
            r#"[{"symbol":"BTCUSDC","type":"stop_market","side":"sell","amount":1,"price":48000}]"#,
        );
        let out = actions(&mut e);
        assert!(done(out.clone(), 2).is_err());
        assert!(
            !out.iter().any(|a| matches!(a, Action::Http(_))),
            "missing fields erased contradictory native evidence"
        );
    }
}

#[test]
fn lost_place_cancel_and_amend_preserve_optimistic_state_and_reconcile_without_replay() {
    use safe_cex_engine::model::OrderStatus;
    for kind in [0, 1, 2] {
        let (mut e, _) = ready();
        requests(&mut e);
        if kind == 0 {
            place(
                &mut e,
                71,
                r#"[{"symbol":"BTCUSDC","type":"limit","side":"buy","amount":1,"price":50000}]"#,
            );
        } else {
            e.handle(
                2000.0,
                Event::Command(if kind == 1 {
                    Command::CancelOrders {
                        command: 71,
                        ids: vec!["9007199254740993".into()],
                    }
                } else {
                    Command::AmendOrder {
                        command: 71,
                        id: "9007199254740993".into(),
                        price: Some(50001.0),
                        amount: None,
                    }
                }),
            );
        }
        let request = requests(&mut e).pop().unwrap();
        let before = e.store().orders().to_vec();
        e.handle(
            2001.0,
            Event::HttpFailed {
                request: request.id,
                error: "timeout after acceptance",
            },
        );
        let out = actions(&mut e);
        assert_eq!(e.store().orders().len(), before.len());
        let expected = [
            OrderStatus::Creating,
            OrderStatus::Canceling,
            OrderStatus::Updating,
        ][kind];
        assert!(e.store().orders().iter().any(|o| o.status == expected));
        assert!(out.iter().any(|a| matches!(a, Action::Http(r) if r.method == safe_cex_engine::Method::Get && r.url.contains("orders?status=INCOMPLETE"))));
        assert!(
            !out.iter()
                .any(|a| matches!(a, Action::Http(r) if r.method != safe_cex_engine::Method::Get))
        );
        let error = done(out, 71).unwrap_err().to_ascii_lowercase();
        assert!(
            error.contains("confirm")
                && error
                    .to_ascii_lowercase()
                    .replace("check your open orders", "check open orders")
                    .contains("check open orders"),
            "{error}"
        );
    }
}

#[test]
fn uncertain_placement_is_retired_only_by_a_successful_fresh_order_snapshot() {
    for status in [200, 503] {
        let (mut e, _) = ready();
        requests(&mut e);
        place(
            &mut e,
            81,
            r#"[{"symbol":"BTCUSDC","type":"limit","side":"buy","amount":1,"price":50000}]"#,
        );
        let write = requests(&mut e).pop().unwrap();
        e.handle(
            2001.0,
            Event::HttpFailed {
                request: write.id,
                error: "lost response",
            },
        );
        let fresh = requests(&mut e)
            .into_iter()
            .find(|r| r.url.contains("/v1/orders?"))
            .unwrap();
        assert!(e.store().order("pending:81").is_some());
        let body = format!(
            r#"{{"success":true,"data":{{"rows":[{}],"meta":{{"total":1}}}}}}"#,
            ORDER.replace("9007199254740993", "9007199254740994")
        );
        reply(&mut e, &fresh, status, &body);
        assert_eq!(e.store().order("pending:81").is_some(), status != 200);
        if status == 200 {
            assert!(e.store().order("9007199254740994").is_some());
        }
    }
}

#[test]
fn app_shaped_standalone_stops_accept_the_same_trigger_and_price() {
    for (kind, native_kind, price) in [
        ("stop_market", "STOP_LOSS", 48000),
        ("take_profit_market", "TAKE_PROFIT", 56000),
    ] {
        let (mut e, _) = ready();
        requests(&mut e);
        place(
            &mut e,
            91,
            &format!(
                r#"[{{"symbol":"BTCUSDC","type":"{kind}","side":"sell","amount":1,"price":{price},"triggerPrice":{price},"reduceOnly":true,"close":true,"triggerType":"mark_price"}}]"#
            ),
        );
        let writes = requests(&mut e);
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].method, safe_cex_engine::Method::Post);
        assert!(writes[0].url.ends_with("/v1/algo/order"));
        let payload = body(&writes[0]);
        assert_eq!(payload["algo_type"], "POSITIONAL_TP_SL");
        assert_eq!(payload["child_orders"].as_array().unwrap().len(), 1);
        assert_eq!(payload["child_orders"][0]["algo_type"], native_kind);
        assert_eq!(
            payload["child_orders"][0]["trigger_price"],
            price.to_string()
        );
        assert_eq!(payload["child_orders"][0]["type"], "CLOSE_POSITION");
    }
}

/// TEAL-956: Auto SL asks for a whole-position stop with amount 0, and every Orderly
/// stop is already sent as the position's `CLOSE_POSITION` leg.
#[test]
fn whole_position_stops_with_amount_zero_reach_the_venue() {
    for (kind, native_kind, side, price) in [
        ("stop_market", "STOP_LOSS", "sell", 48000),
        ("take_profit_market", "TAKE_PROFIT", "sell", 56000),
        ("stop_market", "STOP_LOSS", "buy", 54000),
    ] {
        let (mut e, _) = ready();
        requests(&mut e);
        place(
            &mut e,
            94,
            &format!(
                r#"[{{"symbol":"BTCUSDC","type":"{kind}","side":"{side}","amount":0,"price":{price},"triggerPrice":{price},"reduceOnly":true,"triggerType":"mark_price"}}]"#
            ),
        );
        let writes = requests(&mut e);
        assert_eq!(writes.len(), 1, "{kind} {side}");
        assert!(writes[0].url.ends_with("/v1/algo/order"));
        let payload = body(&writes[0]);
        assert_eq!(payload["algo_type"], "POSITIONAL_TP_SL");
        assert_eq!(
            payload["margin_mode"],
            if side == "sell" { "CROSS" } else { "ISOLATED" }
        );
        let child = &payload["child_orders"][0];
        assert_eq!(child["algo_type"], native_kind);
        assert_eq!(child["type"], "CLOSE_POSITION");
        assert_eq!(child["side"], side.to_ascii_uppercase());
        assert_eq!(child["trigger_price"], price.to_string());
    }
}

#[test]
fn whole_position_stop_without_a_position_uses_the_selected_margin_mode() {
    let flat = r#"{"success":true,"data":{"rows":[],"total_collateral_value":10000,"free_collateral":10000}}"#;
    let (mut e, _) = ready_with(ORDER, "[]", flat);
    requests(&mut e);
    place(
        &mut e,
        96,
        r#"[{"symbol":"BTCUSDC","type":"stop_market","side":"sell","amount":0,"price":48000,"reduceOnly":true}]"#,
    );
    let writes = requests(&mut e);
    assert_eq!(writes.len(), 1);
    let payload = body(&writes[0]);
    assert_eq!(payload["algo_type"], "POSITIONAL_TP_SL");
    assert_eq!(payload["margin_mode"], "CROSS");
    assert_eq!(payload["child_orders"][0]["type"], "CLOSE_POSITION");
}

#[test]
fn other_sizes_keep_the_amount_check_before_writes() {
    const ZERO: &str = "Order size 0 for BTCUSDC is not a valid size.";
    for (order, expected) in [
        (
            r#"{"symbol":"BTCUSDC","type":"limit","side":"buy","amount":0,"price":50000}"#,
            ZERO,
        ),
        (
            r#"{"symbol":"BTCUSDC","type":"market","side":"sell","amount":0,"reduceOnly":true}"#,
            ZERO,
        ),
        (
            r#"{"symbol":"BTCUSDC","type":"stop_market","side":"sell","amount":-1,"price":48000}"#,
            "Order size -1 for BTCUSDC is not a valid size.",
        ),
        (
            r#"{"symbol":"BTCUSDC","type":"stop_market","side":"sell","amount":0.0001,"price":48000}"#,
            "below Orderly's smallest order step",
        ),
        (
            r#"{"symbol":"BTCUSDC","type":"limit","side":"buy","amount":0,"price":50000,"stopLoss":48000}"#,
            ZERO,
        ),
    ] {
        let (mut e, _) = ready();
        requests(&mut e);
        place(&mut e, 95, &format!("[{order}]"));
        let out = actions(&mut e);
        assert!(!out.iter().any(|action| matches!(action, Action::Http(_))));
        let error = done(out, 95).expect_err(order);
        assert!(error.contains(expected), "{order}: {error}");
    }
}

#[test]
fn positional_trigger_rejects_different_prices_and_opening_conditionals_before_writes() {
    for order in [
        r#"{"symbol":"BTCUSDC","type":"stop_market","side":"sell","amount":1,"price":48000,"triggerPrice":47999}"#,
        r#"{"symbol":"BTCUSDC","type":"take_profit_market","side":"sell","amount":1,"price":56000,"triggerPrice":56001}"#,
        r#"{"symbol":"BTCUSDC","type":"conditional","side":"sell","amount":1,"price":48000,"triggerPrice":48000}"#,
        r#"{"symbol":"BTCUSDC","type":"limit","side":"sell","amount":1,"price":48000,"triggerPrice":48000}"#,
    ] {
        let (mut e, _) = ready();
        requests(&mut e);
        place(&mut e, 92, &format!("[{order}]"));
        let out = actions(&mut e);
        assert!(!out.iter().any(|action| matches!(action, Action::Http(_))));
        assert!(done(out, 92).is_err());
    }
}

fn unrelated_protection(side: &str, margin: &str) -> String {
    let finite = ALGO
        .replace("POSITIONAL_TP_SL", "TP_SL")
        .replace("CLOSE_POSITION", "MARKET")
        .replace("\"quantity\":0", "\"quantity\":0.1")
        .replace("100", "200")
        .replace("101", "201")
        .replace("102", "202")
        .replace("SELL", side)
        .replace("CROSS", margin);
    let trailing = format!(
        r#"{{"algo_order_id":700,"root_algo_order_id":700,"symbol":"PERP_BTC_USDC","algo_type":"TRAILING_STOP","algo_status":"NEW","margin_mode":"{margin}","side":"{side}","type":"MARKET","reduce_only":true,"quantity":0.25,"trigger_price":50000}}"#
    );
    format!("[{},{}]", &finite[1..finite.len() - 1], trailing)
}

#[test]
fn standalone_sl_tp_leave_same_side_trailing_and_quantity_protections_untouched() {
    for (side, margin) in [("SELL", "CROSS"), ("BUY", "ISOLATED")] {
        for (kind, native_kind, price) in [
            ("stop_market", "STOP_LOSS", 48000),
            ("take_profit_market", "TAKE_PROFIT", 56000),
        ] {
            let algos = unrelated_protection(side, margin);
            let (mut e, _) = ready_with(ORDER, &algos, POSITIONS);
            assert!(e.store().loaded().orders);
            assert!(e.store().order("700").is_some());
            let before = e.store().orders().to_vec();
            requests(&mut e);
            place(
                &mut e,
                93,
                &format!(
                    r#"[{{"symbol":"BTCUSDC","type":"{kind}","side":"{}","amount":1,"price":{price},"triggerPrice":{price},"reduceOnly":true}}]"#,
                    side.to_ascii_lowercase()
                ),
            );
            let writes = requests(&mut e);
            assert_eq!(writes.len(), 1);
            assert_eq!(
                writes[0].method,
                safe_cex_engine::Method::Post,
                "must not cancel unrelated protection"
            );
            assert_eq!(
                body(&writes[0])["child_orders"][0]["algo_type"],
                native_kind
            );
            for old in before {
                let current = e.store().order(&old.id).unwrap();
                assert_eq!(current.status, old.status);
                assert_eq!(current.price, old.price);
            }
        }
    }
}

#[test]
fn replacing_full_position_pair_does_not_cancel_independent_finite_or_trailing_roots() {
    for (side, margin) in [("SELL", "CROSS"), ("BUY", "ISOLATED")] {
        for (kind, price) in [("stop_market", 48000), ("take_profit_market", 56000)] {
            let unrelated = unrelated_protection(side, margin);
            let full = ALGO.replace("SELL", side).replace("CROSS", margin);
            let algos = format!(
                "[{},{}]",
                &full[1..full.len() - 1],
                &unrelated[1..unrelated.len() - 1]
            );
            let (mut e, socket) = ready_with(ORDER, &algos, POSITIONS);
            requests(&mut e);
            place(
                &mut e,
                94,
                &format!(
                    r#"[{{"symbol":"BTCUSDC","type":"{kind}","side":"{}","amount":1,"price":{price},"triggerPrice":{price},"reduceOnly":true}}]"#,
                    side.to_ascii_lowercase()
                ),
            );
            let writes = requests(&mut e);
            assert_eq!(writes.len(), 1);
            assert_eq!(writes[0].method, safe_cex_engine::Method::Delete);
            assert!(writes[0].url.contains("order_id=100&"));
            reply(
                &mut e,
                &writes[0],
                200,
                r#"{"success":true,"data":{"status":"CANCEL_SENT"}}"#,
            );
            requests(&mut e);
            ws(
                &mut e,
                socket,
                r#"{"topic":"algoexecutionreportv2","ts":3000,"data":{"algoOrderId":100,"rootAlgoOrderId":100,"symbol":"PERP_BTC_USDC","algoType":"POSITIONAL_TP_SL","algoStatus":"CANCELLED","seq":5}}"#,
            );
            let writes = requests(&mut e);
            assert_eq!(writes.len(), 1);
            assert_eq!(writes[0].method, safe_cex_engine::Method::Post);
            let children = body(&writes[0])["child_orders"].as_array().unwrap().clone();
            assert_eq!(children.len(), 2);
            assert_eq!(
                children[0]["trigger_price"],
                if kind == "stop_market" {
                    "48000"
                } else {
                    "49000"
                }
            );
            assert_eq!(
                children[1]["trigger_price"],
                if kind == "take_profit_market" {
                    "56000"
                } else {
                    "55000"
                }
            );
            for id in ["201", "202", "700"] {
                assert_eq!(
                    e.store().order(id).unwrap().status,
                    safe_cex_engine::model::OrderStatus::Open
                );
            }
        }
    }
}

#[test]
fn mixed_full_and_quantity_siblings_cannot_be_dropped_by_parent_replacement() {
    let algos = ALGO.replace("\"algo_type\":\"TAKE_PROFIT\",\"side\":\"SELL\",\"algo_status\":\"NEW\",\"trigger_price\":55000,\"type\":\"CLOSE_POSITION\",\"reduce_only\":true,\"quantity\":0", "\"algo_type\":\"TAKE_PROFIT\",\"side\":\"SELL\",\"algo_status\":\"NEW\",\"trigger_price\":55000,\"type\":\"MARKET\",\"reduce_only\":true,\"quantity\":0.1");
    assert_ne!(algos, ALGO);
    let (mut e, _) = ready_with(ORDER, &algos, POSITIONS);
    requests(&mut e);
    place(
        &mut e,
        95,
        r#"[{"symbol":"BTCUSDC","type":"stop_market","side":"sell","amount":1,"price":48000,"triggerPrice":48000}]"#,
    );
    let out = actions(&mut e);
    assert!(!out.iter().any(|action| matches!(action, Action::Http(_))));
    assert!(done(out, 95).is_err());
    assert_eq!(e.store().order("102").unwrap().amount, 0.1);
    assert_eq!(
        e.store().order("102").unwrap().status,
        safe_cex_engine::model::OrderStatus::Open
    );
}

#[test]
fn ambiguous_http_or_success_ack_preserves_pending_writes_and_retires_stale_reads() {
    use safe_cex_engine::model::OrderStatus;
    use safe_cex_engine::{Method, Response};
    for (status, body) in [
        (408, "request timeout"),
        (500, "internal error"),
        (503, "unavailable"),
        (504, "gateway timeout"),
        (200, "truncated"),
        (200, r#"{"success":true,"data":{}}"#),
    ] {
        for operation in [0, 1, 2] {
            let (mut e, _) = ready();
            let held: Vec<_> = requests(&mut e)
                .into_iter()
                .filter(|r| r.url.contains("/v1/orders?"))
                .collect();
            assert!(
                !held.is_empty(),
                "fixture must hold a pre-write authoritative read"
            );
            if operation == 0 {
                place(
                    &mut e,
                    81,
                    r#"[{"symbol":"BTCUSDC","type":"limit","side":"buy","amount":1,"price":50000}]"#,
                );
            } else {
                e.handle(
                    2000.,
                    Event::Command(if operation == 1 {
                        Command::CancelOrders {
                            command: 81,
                            ids: vec!["9007199254740993".into()],
                        }
                    } else {
                        Command::AmendOrder {
                            command: 81,
                            id: "9007199254740993".into(),
                            price: Some(50001.),
                            amount: None,
                        }
                    }),
                );
            }
            let write = requests(&mut e).pop().unwrap();
            let id = if operation == 0 {
                "pending:81"
            } else {
                "9007199254740993"
            };
            e.handle(
                2001.,
                Event::HttpResponse {
                    request: write.id,
                    response: Response {
                        status,
                        headers: "",
                        body,
                    },
                },
            );
            let out = actions(&mut e);
            let expected = [
                OrderStatus::Creating,
                OrderStatus::Canceling,
                OrderStatus::Updating,
            ][operation];
            assert_eq!(
                e.store().order(id).unwrap().status,
                expected,
                "{status}: {body}"
            );
            assert!(
                !out.iter()
                    .any(|a| matches!(a, Action::Http(r) if r.method != Method::Get)),
                "ambiguous write must never retry"
            );
            let fresh = out
                .iter()
                .find_map(|a| match a {
                    Action::Http(r) if r.url.contains("/v1/orders?") => Some(r.clone()),
                    _ => None,
                })
                .unwrap();
            assert!(done(out, 81).is_err());
            for read in held {
                e.handle(
                    2002.,
                    Event::HttpResponse {
                        request: read.id,
                        response: Response {
                            status: 200,
                            headers: "",
                            body: r#"{"success":true,"data":{"rows":[],"meta":{"total":0}}}"#,
                        },
                    },
                );
            }
            assert_eq!(
                e.store().order(id).unwrap().status,
                expected,
                "pre-write read must remain stale"
            );
            e.handle(
                2003.,
                Event::HttpResponse {
                    request: fresh.id,
                    response: Response {
                        status: 200,
                        headers: "",
                        body: r#"{"success":true,"data":{"rows":[],"meta":{"total":0}}}"#,
                    },
                },
            );
            assert!(
                e.store().order(id).is_none(),
                "fresh complete read retires optimistic state"
            );
        }
    }
}

#[test]
fn definite_native_rejection_still_restores_optimistic_order_state() {
    use safe_cex_engine::model::OrderStatus;
    let (mut e, _) = ready();
    requests(&mut e);
    e.handle(
        2000.,
        Event::Command(Command::CancelOrders {
            command: 82,
            ids: vec!["9007199254740993".into()],
        }),
    );
    let write = requests(&mut e).pop().unwrap();
    reply(
        &mut e,
        &write,
        400,
        r#"{"success":false,"code":-1005,"message":"Invalid order id"}"#,
    );
    assert!(done(actions(&mut e), 82).is_err());
    assert_eq!(
        e.store().order("9007199254740993").unwrap().status,
        OrderStatus::Open
    );
}

#[test]
fn invalid_dynamic_leverage_limits_reject_without_native_write() {
    for (min, max) in [
        (30.0, 20.0),
        (f64::NAN, 20.0),
        (1.0, 0.0),
        (1.0, f64::INFINITY),
    ] {
        let (mut e, _) = ready();
        actions(&mut e);
        e.store_mut().update_markets(|market| {
            market.limits.leverage.min = min;
            market.limits.leverage.max = max;
        });
        e.handle(
            2000.0,
            Event::Command(Command::SetLeverage {
                command: 99,
                symbol: "BTCUSDC".into(),
                leverage: 5.0,
                side: None,
            }),
        );
        let out = actions(&mut e);
        assert!(!out.iter().any(|action| matches!(action, Action::Http(_))));
        assert!(done(out, 99).unwrap_err().contains("leverage limits"));
    }
}

#[test]
fn accepted_global_leverage_continues_past_invalid_market_limits() {
    use safe_cex_engine::model::MarginType;
    let (mut e, _) = ready();
    actions(&mut e);
    e.handle(
        2000.,
        Event::Command(Command::SetMarginType {
            command: 100,
            symbol: "ETHUSDC".into(),
            isolated: false,
        }),
    );
    let r = requests(&mut e).pop().unwrap();
    reply(&mut e, &r, 200, r#"{"success":true}"#);
    assert!(done(actions(&mut e), 100).is_ok());
    let mut markets = e.store().markets().to_vec();
    let mut sol = markets[0].clone();
    sol.id = "SOL/USDC:USDC".into();
    sol.symbol = "SOLUSDC".into();
    sol.base = "SOL".into();
    sol.limits.leverage.max = 30.;
    markets[1].limits.leverage.min = 50.;
    markets[1].limits.leverage.max = 10.;
    markets.push(sol);
    e.store_mut().set_markets(markets);
    let positions = e.store().positions().to_vec();
    let cross = positions
        .iter()
        .find(|p| p.margin_type == Some(MarginType::Cross))
        .unwrap()
        .clone();
    let isolated = positions
        .iter()
        .find(|p| p.margin_type == Some(MarginType::Isolated))
        .unwrap()
        .clone();
    let mut rows = vec![isolated.clone()];
    for symbol in ["BTCUSDC", "ETHUSDC", "SOLUSDC"] {
        let mut p = cross.clone();
        p.id = symbol.into();
        p.symbol = symbol.into();
        rows.push(p);
    }
    e.store_mut().set_positions(rows);
    e.handle(
        2000.,
        Event::Command(Command::SetLeverage {
            command: 101,
            symbol: String::new(),
            leverage: 80.,
            side: None,
        }),
    );
    let r = requests(&mut e).pop().unwrap();
    assert_eq!(body(&r)["leverage"], 80.);
    assert!(body(&r).get("symbol").is_none());
    reply(&mut e, &r, 200, r#"{"success":true}"#);
    let out = actions(&mut e);
    assert!(out.iter().any(|a|matches!(a,Action::Notice(safe_cex_engine::Notice::Event(safe_cex_engine::LogEvent { level: safe_cex_engine::Level::Warn, message, .. })) if message.contains("ETHUSDC") && message.contains("confirmed account leverage"))));
    assert!(done(out, 101).is_ok());
    for (symbol, expected) in [("BTCUSDC", 80.), ("ETHUSDC", 80.), ("SOLUSDC", 30.)] {
        assert_eq!(e.store().setting(symbol).unwrap().leverage, expected);
        assert_eq!(
            e.store()
                .positions()
                .iter()
                .find(|p| p.id == symbol)
                .unwrap()
                .leverage,
            expected
        );
    }
    assert_eq!(
        e.store()
            .positions()
            .iter()
            .find(|p| p.id == isolated.id)
            .unwrap()
            .leverage,
        isolated.leverage
    );
}

fn outcome(out: Vec<Action>, id: u32) -> Option<Option<safe_cex_engine::Outcome>> {
    out.into_iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { command, error }) if command == id => {
            Some(error.outcome)
        }
        _ => None,
    })
}

// These replies follow physical dispatch, even when their body claims refusal.
const AMBIGUOUS_WRITES: &[(u16, &str)] = &[
    (429, "{}"),
    (429, r#"{"success":false,"code":-1001,"message":"refused"}"#),
    (
        200,
        r#"{"success":false,"code":-1003,"message":"rate limit"}"#,
    ),
    (
        400,
        r#"{"success":false,"code":-1003,"message":"rate limit"}"#,
    ),
    (408, r#"{"success":false,"code":-1103,"message":"refused"}"#),
    (500, r#"{"success":false,"code":-1001,"message":"refused"}"#),
    (502, "bad gateway"),
    (503, r#"{"success":false,"code":-1103,"message":"refused"}"#),
    (504, "gateway timeout"),
];

#[test]
fn aggregation_normalizes_transport_and_native_unknown_warnings() {
    use safe_cex_engine::{ErrorKind, Method, Outcome};
    let refused = Some((400, r#"{"success":false,"code":-1103,"message":"refused"}"#));
    let rate = Some((
        429,
        r#"{"success":false,"code":-1003,"message":"rate limit"}"#,
    ));
    let native = [-1000, -1011, -1012]
        .map(|code| format!(r#"{{"success":false,"code":{code},"message":"native uncertainty"}}"#));
    for (first_reply, second_reply) in [
        (refused, None),
        (None, refused),
        (None, rate),
        (rate, None),
        (Some((200, native[0].as_str())), rate),
        (Some((200, native[1].as_str())), rate),
        (Some((200, native[2].as_str())), rate),
    ] {
        let (mut e, _) = ready();
        requests(&mut e);
        e.handle(
            2000.,
            Event::Command(Command::CancelSymbolOrders {
                command: 91,
                symbol: "BTCUSDC".into(),
            }),
        );
        for (reply_shape, path) in [
            (first_reply, "/v1/orders?"),
            (second_reply, "/v1/algo/orders?"),
        ] {
            let writes: Vec<_> = requests(&mut e)
                .into_iter()
                .filter(|r| r.method != Method::Get)
                .collect();
            assert_eq!(
                writes.len(),
                1,
                "exactly one independent cancellation: {writes:?}"
            );
            let request = &writes[0];
            assert_eq!(request.method, Method::Delete);
            assert!(request.url.contains(path));
            if let Some((status, body)) = reply_shape {
                reply(&mut e, request, status, body);
            } else {
                e.handle(
                    2000.,
                    Event::HttpFailed {
                        request: request.id,
                        error: "fixture connection reset",
                    },
                );
            }
        }
        let out = actions(&mut e);
        assert!(
            !out.iter()
                .any(|a| matches!(a, Action::Http(r) if r.method != Method::Get)),
            "no resend or put-back: {out:?}"
        );
        let errors: Vec<_> = out
            .iter()
            .filter_map(|a| match a {
                Action::Notice(Notice::CommandFailed { command: 91, error }) => Some(error),
                _ => None,
            })
            .collect();
        assert_eq!(errors.len(), 1);
        let error = errors[0];
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        let text = error.legacy_text().to_ascii_lowercase();
        assert!(
            text.contains("confirm")
                && text
                    .to_ascii_lowercase()
                    .replace("check your open orders", "check open orders")
                    .contains("check open orders"),
            "{error:?}"
        );
        assert!(
            !text.contains("refused") && !text.contains("connection reset"),
            "{text}"
        );
        if first_reply.is_none() || first_reply == refused {
            assert_eq!(error.kind, Some(ErrorKind::Network));
            assert_eq!(
                error.venue_message.as_deref(),
                Some("fixture connection reset")
            );
        } else if first_reply == rate {
            assert_eq!(error.kind, Some(ErrorKind::RateLimited));
            assert_eq!(error.venue_code.as_deref(), Some("-1003"));
            assert_eq!(
                error.venue_message.as_deref(),
                Some("Orderly HTTP 429: rate limit")
            );
        } else if let Some((_, body)) = first_reply {
            assert!(
                error
                    .venue_message
                    .as_deref()
                    .unwrap()
                    .contains("native uncertainty")
            );
            let body: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(error.venue_code, Some(body["code"].to_string()));
        }
    }
}

#[test]
fn aggregation_keeps_unknown_warning_for_mixed_family_cancellation() {
    use safe_cex_engine::{Method, Outcome};
    let refused = (400, r#"{"success":false,"code":-1103,"message":"refused"}"#);
    let rate_limited = [(
        429,
        r#"{"success":false,"code":-1003,"message":"rate limit"}"#,
    )];
    for ambiguous_first in [false, true] {
        for &(status, body) in rate_limited.iter().chain(AMBIGUOUS_WRITES) {
            let (mut e, _) = ready();
            requests(&mut e);
            e.handle(
                2000.,
                Event::Command(Command::CancelSymbolOrders {
                    command: 91,
                    symbol: "BTCUSDC".into(),
                }),
            );
            let first = requests(&mut e)
                .into_iter()
                .find(|r| r.method == Method::Delete)
                .unwrap();
            assert!(first.url.contains("/v1/orders?"));
            let (first_status, first_body) = if ambiguous_first {
                (status, body)
            } else {
                refused
            };
            reply(&mut e, &first, first_status, first_body);
            let between = actions(&mut e);
            let writes: Vec<_> = between
                .iter()
                .filter_map(|a| match a {
                    Action::Http(r) if r.method != Method::Get => Some(r),
                    _ => None,
                })
                .collect();
            assert_eq!(
                writes.len(),
                1,
                "only the independent algo cancellation follows: {between:?}"
            );
            assert_eq!(writes[0].method, Method::Delete);
            assert!(writes[0].url.contains("/v1/algo/orders?"));
            let (last_status, last_body) = if ambiguous_first {
                refused
            } else {
                (status, body)
            };
            reply(&mut e, writes[0], last_status, last_body);
            let out = actions(&mut e);
            assert!(
                !out.iter()
                    .any(|a| matches!(a, Action::Http(r) if r.method != Method::Get)),
                "no resend or put-back: {out:?}"
            );
            let errors: Vec<_> = out
                .iter()
                .filter_map(|a| match a {
                    Action::Notice(Notice::CommandFailed { command: 91, error }) => Some(error),
                    _ => None,
                })
                .collect();
            assert_eq!(errors.len(), 1);
            let error = errors[0];
            assert_eq!(error.outcome, Some(Outcome::Unknown));
            let text = error.legacy_text().to_ascii_lowercase();
            assert!(
                text.contains("confirm")
                    && text
                        .to_ascii_lowercase()
                        .replace("check your open orders", "check open orders")
                        .contains("check open orders"),
                "first ambiguous={ambiguous_first}, response={status}: {error:?}"
            );
            assert!(!text.contains("refused"), "{text}");
            if matches!(status, 200 | 400) {
                assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::RateLimited));
                assert_eq!(error.venue_code.as_deref(), Some("-1003"));
            }
        }
    }

    // Two definitive failures still report the first refusal as before.
    let (mut e, _) = ready();
    requests(&mut e);
    e.handle(
        2000.,
        Event::Command(Command::CancelSymbolOrders {
            command: 91,
            symbol: "BTCUSDC".into(),
        }),
    );
    for message in ["first refused", "second refused"] {
        let r = requests(&mut e)
            .into_iter()
            .find(|r| r.method == Method::Delete)
            .unwrap();
        reply(
            &mut e,
            &r,
            400,
            &format!(r#"{{"success":false,"code":-1103,"message":"{message}"}}"#),
        );
    }
    let out = actions(&mut e);
    assert_eq!(outcome(out.clone(), 91), Some(Some(Outcome::Rejected)));
    assert!(done(out, 91).unwrap_err().contains("first refused"));
}

fn assert_dispatched_unknown(
    e: &mut Driver,
    request: &safe_cex_engine::HttpRequest,
    status: u16,
    body: &str,
    setting: bool,
) {
    use safe_cex_engine::{Method, Outcome};
    assert_ne!(
        request.method,
        Method::Get,
        "must physically dispatch a write"
    );
    reply(e, request, status, body);
    let out = actions(e);
    assert!(
        !out.iter()
            .any(|a| matches!(a, Action::Http(r) if r.method != Method::Get)),
        "no resend or put-back: {out:?}"
    );
    let errors: Vec<_> = out
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 91, error }) => Some(error),
            _ => None,
        })
        .collect();
    assert_eq!(errors.len(), 1, "{status} {body}: {out:?}");
    let error = errors[0];
    assert_eq!(
        error.outcome,
        Some(Outcome::Unknown),
        "{status} {body}: {error:?}"
    );
    let text = error.legacy_text().to_ascii_lowercase();
    // A setting is no order, so its guidance names the setting (TEALSTREET-NEXT-ESS).
    let guidance = if setting {
        text.contains("check the setting before trying again") && !text.contains("open orders")
    } else {
        text.replace("check your open orders", "check open orders")
            .contains("check open orders")
    };
    assert!(text.contains("confirm") && guidance, "{text}");
    assert!(
        !text.contains("refused") && !text.contains("no stop"),
        "{text}"
    );
}

#[test]
fn dispatched_ambiguous_ordinary_writes_are_unknown_without_resend() {
    for &(status, body) in AMBIGUOUS_WRITES {
        for operation in ["create", "amend", "cancel", "leverage", "margin"] {
            let (mut e, _) = ready();
            requests(&mut e);
            let command = match operation {
                "create" => Command::PlaceOrders { command: 91, orders: serde_json::from_str(r#"[{"symbol":"BTCUSDC","type":"limit","side":"buy","amount":1,"price":50000}]"#).unwrap() },
                "amend" => Command::AmendOrder { command: 91, id: "9007199254740993".into(), price: Some(50001.), amount: None },
                "cancel" => Command::CancelOrders { command: 91, ids: vec!["9007199254740993".into()] },
                "leverage" => Command::SetLeverage { command: 91, symbol: "BTCUSDC".into(), leverage: 20., side: None },
                "margin" => Command::SetMarginType { command: 91, symbol: "BTCUSDC".into(), isolated: true },
                _ => unreachable!(),
            };
            e.handle(2000., Event::Command(command));
            let writes = requests(&mut e);
            assert_eq!(writes.len(), 1, "{operation}: {writes:?}");
            let setting = matches!(operation, "leverage" | "margin");
            assert_dispatched_unknown(&mut e, &writes[0], status, body, setting);
        }
    }
}

#[test]
fn dispatched_ambiguous_protective_writes_are_unknown_without_put_back() {
    use safe_cex_engine::Method;
    for &(status, body) in AMBIGUOUS_WRITES {
        for leg in ["create", "cancel", "amend-cancel", "replacement"] {
            let (mut e, socket) =
                ready_with(ORDER, if leg == "create" { "[]" } else { ALGO }, POSITIONS);
            requests(&mut e);
            if leg == "cancel" {
                e.handle(
                    2000.,
                    Event::Command(Command::CancelOrders {
                        command: 91,
                        ids: vec!["101".into(), "102".into()],
                    }),
                );
            } else {
                place(
                    &mut e,
                    91,
                    r#"[{"symbol":"BTCUSDC","type":"stop_market","side":"sell","amount":1,"price":48000}]"#,
                );
            }
            let mut writes = requests(&mut e);
            assert_eq!(writes.len(), 1, "{leg}: {writes:?}");
            if leg == "replacement" {
                assert_eq!(writes[0].method, Method::Delete);
                reply(
                    &mut e,
                    &writes[0],
                    200,
                    r#"{"success":true,"data":{"status":"CANCEL_SENT"}}"#,
                );
                assert!(!requests(&mut e).iter().any(|r| r.method != Method::Get));
                ws(
                    &mut e,
                    socket,
                    r#"{"topic":"algoexecutionreportv2","ts":3000,"data":{"algoOrderId":100,"rootAlgoOrderId":100,"symbol":"PERP_BTC_USDC","algoType":"POSITIONAL_TP_SL","algoStatus":"CANCELLED","seq":5}}"#,
                );
                writes = requests(&mut e)
                    .into_iter()
                    .filter(|r| r.method != Method::Get)
                    .collect();
                assert_eq!(writes.len(), 1);
            }
            assert_dispatched_unknown(&mut e, &writes[0], status, body, false);
        }
    }
}

#[test]
fn lost_and_server_failed_writes_are_unknown_but_rejections_are_not() {
    use safe_cex_engine::Outcome;
    let order = r#"[{"symbol":"BTCUSDC","type":"limit","side":"buy","amount":1,"price":50000}]"#;
    let (mut e, _) = ready();
    requests(&mut e);
    place(&mut e, 1, order);
    let r = requests(&mut e).pop().unwrap();
    e.handle(
        2000.0,
        Event::HttpFailed {
            request: r.id,
            error: "response lost",
        },
    );
    assert_eq!(outcome(actions(&mut e), 1), Some(Some(Outcome::Unknown)));

    let (mut e, _) = ready();
    requests(&mut e);
    place(&mut e, 2, order);
    let r = requests(&mut e).pop().unwrap();
    reply(&mut e, &r, 502, "bad gateway");
    assert_eq!(outcome(actions(&mut e), 2), Some(Some(Outcome::Unknown)));

    let (mut e, _) = ready();
    requests(&mut e);
    place(&mut e, 3, order);
    let r = requests(&mut e).pop().unwrap();
    reply(
        &mut e,
        &r,
        400,
        r#"{"success":false,"code":-1103,"message":"price out of range"}"#,
    );
    assert_eq!(outcome(actions(&mut e), 3), Some(Some(Outcome::Rejected)));

    // A server-side code does not prove the order was refused.
    let (mut e, _) = ready();
    requests(&mut e);
    place(&mut e, 4, order);
    let r = requests(&mut e).pop().unwrap();
    reply(
        &mut e,
        &r,
        400,
        r#"{"success":false,"code":-1012,"message":"rpc rejected"}"#,
    );
    let out = actions(&mut e);
    assert_eq!(outcome(out.clone(), 4), Some(Some(Outcome::Unknown)));
    // Reconciled like a lost write: account state is re-read.
    assert!(
        out.iter()
            .any(|a| matches!(a, Action::Http(r) if r.method == safe_cex_engine::Method::Get))
    );
}

/// Auto SL's amount-0 stop on a side holding pair 100 (stop 49000, take 55000): the old pair is
/// cancelled and confirmed gone, and the rebuild's POST is returned unanswered.
fn rebuild_until_post(
    e: &mut Driver,
    s: safe_cex_engine::SocketId,
) -> safe_cex_engine::HttpRequest {
    requests(e);
    place(
        e,
        1,
        r#"[{"symbol":"BTCUSDC","type":"stop_market","side":"sell","amount":0,"price":48000}]"#,
    );
    let cancel = requests(e).pop().unwrap();
    assert_eq!(cancel.method, safe_cex_engine::Method::Delete);
    reply(
        e,
        &cancel,
        200,
        r#"{"success":true,"data":{"status":"CANCEL_SENT"}}"#,
    );
    ws(
        e,
        s,
        r#"{"topic":"algoexecutionreportv2","ts":3000,"data":{"algoOrderId":100,"rootAlgoOrderId":100,"symbol":"PERP_BTC_USDC","algoType":"POSITIONAL_TP_SL","algoStatus":"CANCELLED","seq":5}}"#,
    );
    let mut posts: Vec<_> = requests(e)
        .into_iter()
        .filter(|r| r.method == safe_cex_engine::Method::Post)
        .collect();
    assert_eq!(posts.len(), 1);
    let post = posts.pop().unwrap();
    assert_eq!(body(&post)["child_orders"][0]["trigger_price"], "48000");
    post
}

fn posts(out: &[Action]) -> Vec<&safe_cex_engine::HttpRequest> {
    out.iter()
        .filter_map(|a| match a {
            Action::Http(r) if r.method == safe_cex_engine::Method::Post => Some(r),
            _ => None,
        })
        .collect()
}

fn events(out: &[Action], code: &str) -> Vec<String> {
    out.iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::Event(event)) if event.code == code => {
                Some(event.message.clone())
            }
            _ => None,
        })
        .collect()
}

const REFUSED: &str = r#"{"success":false,"code":-1103,"message":"trigger price refused"}"#;

/// TEAL-956 hold 1: a refused rebuild puts the cancelled pair back at its own prices, says so,
/// and still fails the command with the refusal.
#[test]
fn a_refused_rebuild_puts_the_previous_pair_back() {
    let (mut e, s) = ready_with(ORDER, ALGO, POSITIONS);
    let post = rebuild_until_post(&mut e, s);
    reply(&mut e, &post, 400, REFUSED);
    let out = actions(&mut e);
    let put_back = posts(&out);
    assert_eq!(
        put_back.len(),
        1,
        "one put-back, never the Auto SL stop again"
    );
    let b = body(put_back[0]);
    assert_eq!(b["algo_type"], "POSITIONAL_TP_SL");
    assert_eq!(b["margin_mode"], "CROSS");
    assert_eq!(b["child_orders"][0]["algo_type"], "STOP_LOSS");
    assert_eq!(b["child_orders"][0]["trigger_price"], "49000");
    assert_eq!(b["child_orders"][1]["algo_type"], "TAKE_PROFIT");
    assert_eq!(b["child_orders"][1]["trigger_price"], "55000");
    let put_back = put_back[0].clone();
    reply(
        &mut e,
        &put_back,
        200,
        r#"{"success":true,"data":{"order_id":200}}"#,
    );
    for (id, kind, price) in [(201, "STOP_LOSS", 49000), (202, "TAKE_PROFIT", 55000)] {
        ws(
            &mut e,
            s,
            &format!(
                r#"{{"topic":"algoexecutionreportv2","ts":3100,"data":{{"algoOrderId":{id},"rootAlgoOrderId":200,"symbol":"PERP_BTC_USDC","algoType":"{kind}","algoStatus":"NEW","type":"CLOSE_POSITION","side":"SELL","triggerPrice":{price},"quantity":0,"reduceOnly":true,"seq":6}}}}"#
            ),
        );
    }
    let out = actions(&mut e);
    assert!(posts(&out).is_empty());
    assert_eq!(
        events(&out, safe_cex_engine::log::code::ORDERS_REPLACED),
        vec![
            "Orderly refused the new order on BTCUSDC, so the previous stop and take profit were put back"
        ]
    );
    // Review B: the side is as it was, so the refusal stays one and Auto SL backs off.
    let error = failure(&out, 1);
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert!(error.partial.is_none());
    assert!(error.message.contains("trigger price refused"), "{error:?}");
    assert_eq!(
        serde_json::to_value(&error).unwrap(),
        serde_json::from_str::<serde_json::Value>(REFUSED_REBUILD_PUT_BACK).unwrap(),
        "the hosted resident's backoff test replays this error"
    );
    assert_eq!(e.store().order("201").unwrap().price, 49000.0);
}

/// The engine error a refused rebuild with a confirmed put-back ends with, as the hosted
/// resident's backoff test replays it.
const REFUSED_REBUILD_PUT_BACK: &str = include_str!("data/refused_rebuild_put_back.json");

fn failure(out: &[Action], id: u32) -> safe_cex_engine::VenueError {
    out.iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command, error }) if *command == id => {
                Some(error.clone())
            }
            _ => None,
        })
        .expect("command failure")
}

/// Review A/B: a side holding only a take profit gets only it back, and the notice says so.
#[test]
fn a_refused_rebuild_beside_a_lone_take_profit_puts_back_only_the_take_profit() {
    let (mut e, s) = ready_with(ORDER, TAKE_PROFIT_ONLY, POSITIONS);
    let post = rebuild_until_post(&mut e, s);
    let b = body(&post);
    assert_eq!(b["child_orders"].as_array().unwrap().len(), 2);
    reply(&mut e, &post, 400, REFUSED);
    let out = actions(&mut e);
    let put_back = posts(&out);
    assert_eq!(put_back.len(), 1);
    let b = body(put_back[0]);
    assert_eq!(b["child_orders"].as_array().unwrap().len(), 1);
    assert_eq!(b["child_orders"][0]["algo_type"], "TAKE_PROFIT");
    assert_eq!(b["child_orders"][0]["trigger_price"], "55000");
    let put_back = put_back[0].clone();
    reply(
        &mut e,
        &put_back,
        200,
        r#"{"success":true,"data":{"order_id":200}}"#,
    );
    ws(
        &mut e,
        s,
        r#"{"topic":"algoexecutionreportv2","ts":3100,"data":{"algoOrderId":202,"rootAlgoOrderId":200,"symbol":"PERP_BTC_USDC","algoType":"TAKE_PROFIT","algoStatus":"NEW","type":"CLOSE_POSITION","side":"SELL","triggerPrice":55000,"quantity":0,"reduceOnly":true,"seq":6}}"#,
    );
    let out = actions(&mut e);
    assert_eq!(
        events(&out, safe_cex_engine::log::code::ORDERS_REPLACED),
        vec!["Orderly refused the new order on BTCUSDC, so the previous take profit was put back"]
    );
    assert_eq!(failure(&out, 1).outcome, Some(Outcome::Rejected));
}

const TAKE_PROFIT_ONLY: &str = r#"[{"algo_order_id":100,"root_algo_order_id":100,"symbol":"PERP_BTC_USDC","algo_type":"POSITIONAL_TP_SL","algo_status":"NEW","margin_mode":"CROSS","child_orders":[{"algo_order_id":102,"root_algo_order_id":100,"algo_type":"TAKE_PROFIT","side":"SELL","algo_status":"NEW","trigger_price":55000,"type":"CLOSE_POSITION","reduce_only":true,"quantity":0}]}]"#;

/// TEAL-956: when the put-back is refused too, the cancelled pair is gone. The notice and the
/// command's error name both legs, the trader's take profit included. Nothing is sent a third time.
#[test]
fn a_refused_put_back_names_the_stop_and_take_profit_it_lost() {
    let (mut e, s) = ready_with(ORDER, ALGO, POSITIONS);
    let post = rebuild_until_post(&mut e, s);
    reply(&mut e, &post, 400, REFUSED);
    let put_back = posts(&actions(&mut e))[0].clone();
    reply(&mut e, &put_back, 400, REFUSED);
    let out = actions(&mut e);
    assert!(posts(&out).is_empty());
    let loud = events(&out, safe_cex_engine::log::code::CHILD_LEG_FAILED);
    assert_eq!(
        loud,
        vec![
            "Orderly could not put back the stop and take profit on BTCUSDC, so it has no stop or take profit. Check open orders"
        ]
    );
    let error = done(out, 1).unwrap_err();
    assert!(
        error.contains("so it has no stop or take profit"),
        "{error}"
    );
    assert!(error.contains("trigger price refused"), "{error}");
}

/// An unanswered put-back may have rested: it is never resent, and the notice says to check.
#[test]
fn an_unknown_put_back_is_never_resent() {
    let (mut e, s) = ready_with(ORDER, ALGO, POSITIONS);
    let post = rebuild_until_post(&mut e, s);
    reply(&mut e, &post, 400, REFUSED);
    let put_back = posts(&actions(&mut e))[0].clone();
    reply(
        &mut e,
        &put_back,
        503,
        r#"{"success":false,"message":"busy"}"#,
    );
    let out = actions(&mut e);
    assert!(posts(&out).is_empty());
    assert_eq!(
        events(&out, safe_cex_engine::log::code::CHILD_LEG_FAILED),
        vec![
            "Orderly could not confirm it put back the stop and take profit on BTCUSDC, so it may have no stop or take profit. Check open orders"
        ]
    );
    let error = done(out, 1).unwrap_err();
    assert!(error.contains("may have no stop"), "{error}");
}

/// An unknown rebuild may have placed Auto SL's stop: nothing is put back or resent.
#[test]
fn an_unknown_rebuild_puts_nothing_back() {
    let (mut e, s) = ready_with(ORDER, ALGO, POSITIONS);
    let post = rebuild_until_post(&mut e, s);
    reply(&mut e, &post, 503, r#"{"success":false,"message":"busy"}"#);
    let out = actions(&mut e);
    assert!(posts(&out).is_empty());
    assert_eq!(
        events(&out, safe_cex_engine::log::code::CHILD_LEG_FAILED),
        vec![
            "Orderly cancelled the previous stop and take profit on BTCUSDC, and the new order may still be open. Check open orders"
        ]
    );
    assert!(done(out, 1).is_err());
}

/// Cancelling only the take profit re-posts the surviving stop alone; if that is refused the side
/// has no stop, and it is said loudly rather than left as a plain cancel failure.
#[test]
fn a_refused_survivor_after_a_take_profit_cancel_says_the_side_has_no_stop() {
    let (mut e, s) = ready_with(ORDER, ALGO, POSITIONS);
    requests(&mut e);
    e.handle(
        2000.0,
        Event::Command(Command::CancelOrders {
            command: 1,
            ids: vec!["102".into()],
        }),
    );
    let cancel = requests(&mut e).pop().unwrap();
    reply(
        &mut e,
        &cancel,
        200,
        r#"{"success":true,"data":{"status":"CANCEL_SENT"}}"#,
    );
    ws(
        &mut e,
        s,
        r#"{"topic":"algoexecutionreportv2","ts":3000,"data":{"algoOrderId":100,"rootAlgoOrderId":100,"symbol":"PERP_BTC_USDC","algoType":"POSITIONAL_TP_SL","algoStatus":"CANCELLED","seq":5}}"#,
    );
    let survivor = posts(&actions(&mut e))[0].clone();
    let b = body(&survivor);
    assert_eq!(b["child_orders"].as_array().unwrap().len(), 1);
    assert_eq!(b["child_orders"][0]["trigger_price"], "49000");
    reply(&mut e, &survivor, 400, REFUSED);
    let out = actions(&mut e);
    assert!(posts(&out).is_empty());
    assert_eq!(
        events(&out, safe_cex_engine::log::code::CHILD_LEG_FAILED),
        vec![
            "Orderly could not put back the stop on BTCUSDC, so it has no stop. Check open orders"
        ]
    );
    assert!(done(out, 1).unwrap_err().contains("so it has no stop"));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn a_write_refused_before_the_host_sends_it_names_its_command_and_reports_not_sent() {
    let (mut e, _) = ready();
    requests(&mut e);
    let resting = e.store().orders().len();
    place(
        &mut e,
        41,
        r#"[{"symbol":"BTCUSDC","type":"limit","side":"buy","amount":1,"price":50000}]"#,
    );
    let write = requests(&mut e).pop().unwrap();
    assert_eq!(e.http_write_commands(write.id), [41]);
    e.legacy_http_not_sent(
        2001.,
        write.id,
        safe_cex_engine::request_context::Error::Revoked,
        safe_cex_engine::VenueError::new("The command ran out of time."),
    );
    let out = actions(&mut e);
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))), "{out:?}");
    let error = out
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 41, error }) => Some(error),
            _ => None,
        })
        .unwrap();
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
    assert_eq!(e.store().orders().len(), resting, "no placeholder row");
}

/// TEAL-1219: a long scaled order goes out one order at a time, inside the documented limit.
#[test]
fn a_long_scaled_order_stays_inside_the_order_limit() {
    for legs in [100, 340] {
        let (mut e, _) = ready();
        let orders = (0..legs)
            .map(|_| {
                serde_json::from_str(
                r#"{"symbol":"BTCUSDC","type":"limit","side":"buy","amount":0.01,"price":50000}"#,
            )
            .unwrap()
            })
            .collect();
        let ladder = safe_cex_engine::test_support::ladder(&mut e, 2_000., orders, |r, n| {
            r.url
                .ends_with("/v1/order")
                .then(|| format!(r#"{{"success":true,"data":{{"order_id":{}}}}}"#, n + 1))
        });
        assert_eq!(ladder.placed(), legs);
        assert_eq!(ladder.sent.len(), legs);
        assert!(ladder.most_in(1_000.) <= 10, "{}", ladder.most_in(1_000.));
    }
}

fn long_ladder(
    commands: Vec<(usize, Command)>,
    between: bool,
) -> safe_cex_engine::test_support::Interrupted {
    let (mut e, _) = ready();
    let order: PlaceOrderOpts = serde_json::from_str(
        r#"{"symbol":"BTCUSDC","type":"limit","side":"buy","amount":0.01,"price":50000}"#,
    )
    .unwrap();
    let orders = vec![order; 200];
    safe_cex_engine::test_support::interrupted(&mut e, 2_000., orders, commands, between, |r, n| {
        use safe_cex_engine::Method;
        let data = match r.method {
            Method::Post => format!(r#"{{"order_id":{}}}"#, n + 1),
            Method::Put => r#"{"status":"EDIT_SENT"}"#.into(),
            Method::Delete if r.url.contains("orders") => r#"{"status":"CANCEL_ALL_SENT"}"#.into(),
            Method::Delete => r#"{"status":"CANCEL_SENT"}"#.into(),
            _ => return None,
        };
        Some(format!(r#"{{"success":true,"data":{data}}}"#))
    })
}
use safe_cex_engine::test_support::LADDER;
const STOPPED: &str = "Placed 50 of 200 orders. 150 weren’t sent because you cancelled the orders.";

/// TEAL-1219: a cancel that covers a long scaled order ends it, and does not wait for it.
#[test]
fn a_cancel_ends_a_long_scaled_order_at_once() {
    let by_id = Command::CancelOrders {
        command: 2,
        ids: vec!["3".into()],
    };
    let symbol = |symbol: &str| Command::CancelSymbolOrders {
        command: 2,
        symbol: symbol.into(),
    };
    // The last is the nuke: every symbol.
    let cancels = [by_id, symbol("BTCUSDC"), symbol("")];
    for (cancel, between) in (cancels.into_iter()).flat_map(|c| [(c.clone(), false), (c, true)]) {
        let run = long_ladder(vec![(50, cancel)], between);
        assert_eq!(run.count("Post"), 50);
        assert!(
            run.at("Delete") > run.sent[49].0,
            "after its last order is answered"
        );
        run.follows_at_once(50, "Delete");
        assert_eq!(run.stopped(LADDER), (50, STOPPED));
        run.succeeded(2);
    }
}

/// TEAL-1219: closing positions never waits behind a long scaled order, which goes on after it.
#[test]
fn a_close_goes_ahead_of_a_long_scaled_order() {
    for between in [false, true] {
        let close = Command::PlaceOrders {
            command: 2,
            orders: vec![
                serde_json::from_str::<PlaceOrderOpts>(
                    r#"{"symbol":"BTCUSDC","type":"market","side":"sell","amount":0.01}"#,
                )
                .unwrap();
                2
            ],
        };
        let run = long_ladder(vec![(50, close)], between);
        run.close_goes_first(50, "MARKET");
        run.succeeded(2);
        run.succeeded(LADDER);
    }
}

/// Twenty closes in one placement are spaced too, and go on by themselves.
#[test]
fn a_long_placement_of_market_orders_runs_to_its_end() {
    let (mut e, _) = ready();
    let order: PlaceOrderOpts =
        serde_json::from_str(r#"{"symbol":"BTCUSDC","type":"market","side":"sell","amount":0.01}"#)
            .unwrap();
    let ladder = safe_cex_engine::test_support::ladder(&mut e, 2_000., vec![order; 20], |r, n| {
        (r.url.ends_with("/v1/order"))
            .then(|| format!(r#"{{"success":true,"data":{{"order_id":{}}}}}"#, n + 1))
    });
    assert_eq!(ladder.placed(), 20);
    assert!(ladder.most_in(1_000.) <= 10, "{}", ladder.most_in(1_000.));
}

#[test]
fn an_unrelated_amend_or_cancel_runs_between_two_legs() {
    for between in [false, true] {
        let amend = Command::AmendOrder {
            command: 2,
            id: "9007199254740993".into(),
            price: Some(50_001.),
            amount: None,
        };
        let cancel = Command::CancelOrders {
            command: 3,
            ids: vec!["9007199254740993".into()],
        };
        let run = long_ladder(vec![(50, amend), (60, cancel)], between);
        run.follows_at_once(50, "Put");
        run.follows_at_once(60, "Delete");
        assert!(run.result(2).is_ok() && run.result(3).is_ok());
        assert_eq!(run.count("Post"), 200);
        assert!(run.result(LADDER).is_ok());
    }
}

/// A position's own stop names its group as parent (TEAL-936), and its edit is still checked: a
/// trigger the mark is already past, or another symbol's price, is refused unsent (TEAL-1252).
#[test]
fn a_standalone_stop_edit_past_the_mark_is_refused_unsent() {
    let amend = |id: &str, price: f64| {
        let (mut e, _) = ready_with(ORDER, ALGO, POSITIONS);
        requests(&mut e);
        assert_eq!(stop_scope(&e, id), STANDALONE);
        let mark = e.store().ticker("BTCUSDC").unwrap().mark;
        assert_eq!(mark, 51_000.0);
        e.handle(
            2000.0,
            Event::Command(Command::AmendOrder {
                command: 1,
                id: id.into(),
                price: Some(price),
                amount: None,
            }),
        );
        actions(&mut e)
    };
    // 101 is the long's stop loss, 102 its take profit.
    for (id, price) in [
        ("101", 51_000.0),
        ("101", 52_000.0),
        ("101", 5_000.0),
        ("102", 50_000.0),
    ] {
        let out = amend(id, price);
        assert!(!out.iter().any(|a| matches!(a, Action::Http(_))), "{price}");
        let refused = out.iter().any(|a| {
            matches!(a, Action::Notice(Notice::CommandFailed { command: 1, error })
                if error.cause_code == Some(safe_cex_engine::ErrorCause::ProtectiveAmendRefused))
        });
        assert!(refused, "{id} at {price}");
    }
    for (id, price) in [("101", 50_999.0), ("101", 30_000.0), ("102", 51_001.0)] {
        let out = amend(id, price);
        assert!(
            out.iter().any(|a| matches!(a, Action::Http(r)
                if r.method == safe_cex_engine::Method::Put)),
            "{id} at {price}"
        );
    }
}

mod several_cancelled {
    //! TEAL-1306: a cancel of several orders sends every cancel it can and answers for each order.
    use super::*;
    use safe_cex_engine::test_support::{cancel_several, rest_orders};

    const IDS: [&str; 3] = ["9001000001", "9001000002", "9001000003"];
    const MISSING: &str = "9001000009";

    /// Each cancel is accepted but that of `refused`.
    fn answer(r: &safe_cex_engine::HttpRequest, refused: &str) -> Option<String> {
        let named = format!("{} {}", r.url, r.body.as_deref().unwrap_or_default());
        let ours = r.method == safe_cex_engine::Method::Delete;
        let refuses = !refused.is_empty() && named.contains(refused);
        ours.then(|| match refuses {
            true => r#"{"success":false,"code":-1005,"message":"no"}"#.to_owned(),
            false => r#"{"success":true,"data":{"status":"CANCEL_SENT"}}"#.to_owned(),
        })
    }

    #[test]
    fn a_missing_order_in_any_place_blocks_no_other() {
        for at in 0..=3 {
            let (mut e, _) = ready();
            rest_orders(&mut e, "BTCUSDC", &IDS);
            let mut ids = IDS.to_vec();
            ids.insert(at, MISSING);
            let run = cancel_several(&mut e, 2000., &ids, |r| answer(r, ""));
            run.sends(&IDS, MISSING);
            let mut expected = ["applied"; 4];
            expected[at] = "notSent";
            run.gives(&expected);
        }
    }

    #[test]
    fn a_refused_cancel_in_any_place_stops_no_other() {
        for at in 0..3 {
            let (mut e, _) = ready();
            rest_orders(&mut e, "BTCUSDC", &IDS);
            let run = cancel_several(&mut e, 2000., &IDS, |r| answer(r, IDS[at]));
            run.sends(&IDS, MISSING);
            let mut expected = ["applied"; 3];
            expected[at] = "notSent";
            run.gives(&expected);
        }
    }
}
