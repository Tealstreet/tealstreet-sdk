#[path = "../support/mod.rs"]
mod support;

use safe_cex_engine::model::OrderSide;
use safe_cex_engine::{Action, Command, Event, Method, Notice};
use support::{ORDER, POSITIONS, actions, ready_ticking, ready_with, reply, requests, ws};

#[test]
fn orderly_stop_fill_evidence_requires_a_terminal_stop_execution() {
    let (mut engine, socket) = ready_with(ORDER, "[]", POSITIONS);
    let cumulative = r#""totalExecutedQuantity":1,"averageExecutedPrice":49000"#;
    let last_only = r#""executedQuantity":1,"executedPrice":49000,"tradeId":401"#;
    for (group, leg, kind, status, execution) in [
        (100, 101, "STOP_LOSS", "PARTIAL_FILLED", cumulative),
        (
            150,
            151,
            "STOP_LOSS",
            "PARTIAL_FILLED",
            r#""totalExecutedQuantity":0.25,"averageExecutedPrice":49000,"rootAlgoStatus":"FILLED""#,
        ),
        (200, 201, "TAKE_PROFIT", "FILLED", cumulative),
        (300, 301, "STOP_LOSS", "FILLED", cumulative),
        (400, 401, "STOP_LOSS", "FILLED", last_only),
    ] {
        ws(
            &mut engine,
            socket,
            &format!(
                r#"{{"topic":"algoexecutionreportv2","ts":3000,"data":{{"algoOrderId":{leg},"rootAlgoOrderId":{group},"symbol":"PERP_BTC_USDC","algoType":"{kind}","algoStatus":"{status}","side":"SELL","triggerPrice":49000,"quantity":1,{execution}}}}}"#
            ),
        );
        let frame = engine.take_frame(3000.0).unwrap();
        let fills = safe_cex_engine::wire::fills(frame).unwrap();
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].order_id, leg.to_string());
    }

    let stop = engine.store().order("301").unwrap();
    assert!(
        stop.extra
            .as_ref()
            .and_then(|extra| extra.stop_scope)
            .is_none()
    );
    engine.store_mut().remove_orders(&["301", "401"]);
    let groups = engine.store().filled_stop_groups().unwrap();
    assert_eq!(groups.len(), 2);
    for (group, expected) in groups.iter().zip(["300", "400"]) {
        assert_eq!(group.group_id, expected);
        assert_eq!(group.symbol, "BTCUSDC");
        assert_eq!(group.side, OrderSide::Sell);
    }
}

#[test]
fn orderly_stop_fill_older_than_the_order_row_keeps_group_evidence() {
    let (mut engine, socket) = ready_with(ORDER, "[]", POSITIONS);
    ws(
        &mut engine,
        socket,
        r#"{"topic":"algoexecutionreportv2","ts":3000,"data":{"algoOrderId":501,"rootAlgoOrderId":500,"symbol":"PERP_BTC_USDC","algoType":"STOP_LOSS","algoStatus":"NEW","side":"SELL","triggerPrice":49000,"quantity":1,"seq":10}}"#,
    );
    assert!(engine.store().order("501").is_some());
    engine.store_mut().remove_orders(&["501"]);

    ws(
        &mut engine,
        socket,
        r#"{"topic":"algoexecutionreportv2","ts":2900,"data":{"algoOrderId":501,"rootAlgoOrderId":500,"symbol":"PERP_BTC_USDC","algoType":"STOP_LOSS","algoStatus":"FILLED","side":"SELL","triggerPrice":49000,"quantity":1,"executedQuantity":1,"executedPrice":49000,"tradeId":501,"seq":9}}"#,
    );
    assert!(engine.store().order("501").is_none());
    let frame = engine.take_frame(3000.0).unwrap();
    let fills = safe_cex_engine::wire::fills(frame).unwrap();
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].order_id, "501");
    let groups = engine.store().filled_stop_groups().unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].group_id, "500");
}

#[test]
fn orderly_stop_fill_replay_keeps_one_fill_and_upgrades_closure() {
    let (mut engine, socket) = ready_with(ORDER, "[]", POSITIONS);
    ws(
        &mut engine,
        socket,
        r#"{"topic":"position","ts":3200,"data":{"positions":[{"symbol":"PERP_BTC_USDC","position_qty":0,"average_open_price":50000,"mark_price":51000,"margin_mode":"CROSS","seq":1}]}}"#,
    );
    ws(
        &mut engine,
        socket,
        r#"{"topic":"position","ts":3300,"data":{"positions":[{"symbol":"PERP_BTC_USDC","position_qty":2,"average_open_price":50000,"mark_price":51000,"margin_mode":"CROSS","seq":2}]}}"#,
    );

    let dated = r#"{"topic":"algoexecutionreportv2","ts":3100,"data":{"algoOrderId":601,"rootAlgoOrderId":600,"symbol":"PERP_BTC_USDC","algoType":"STOP_LOSS","algoStatus":"FILLED","side":"SELL","triggerPrice":49000,"quantity":1,"executedQuantity":1,"executedPrice":49000,"tradeId":700}}"#;
    let undated = dated.replace(r#""ts":3100,"#, "");
    ws(&mut engine, socket, &undated);
    let frame = engine.take_frame(3300.0).unwrap();
    let fills = safe_cex_engine::wire::fills(frame).unwrap();
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].order_id, "601");
    assert!(!engine.store().filled_stop_groups().unwrap()[0].position_closed);

    ws(&mut engine, socket, dated);
    let groups = engine.store().filled_stop_groups().unwrap();
    assert_eq!(groups.len(), 1);
    assert!(groups[0].position_closed);
    let frame = engine
        .take_frame(3300.0)
        .expect("closure update wakes the resident");
    assert!(safe_cex_engine::wire::fills(frame).unwrap().is_empty());

    ws(&mut engine, socket, &undated);
    assert!(engine.store().filled_stop_groups().unwrap()[0].position_closed);
    assert!(engine.take_frame(3300.0).is_none());
}

#[test]
fn orderly_stop_fill_requires_a_position_close_at_or_after_execution() {
    let (mut engine, socket) = ready_with(ORDER, "[]", POSITIONS);
    let position = |engine: &mut support::Driver, at, seq, amount| {
        ws(
            engine,
            socket,
            &format!(
                r#"{{"topic":"position","ts":{at},"data":{{"positions":[{{"symbol":"PERP_BTC_USDC","position_qty":{amount},"average_open_price":50000,"mark_price":51000,"margin_mode":"CROSS","seq":{seq}}}]}}}}"#
            ),
        );
    };
    position(&mut engine, 3100, 1, 0);
    ws(
        &mut engine,
        socket,
        r#"{"topic":"algoexecutionreportv2","ts":3200,"data":{"algoOrderId":601,"rootAlgoOrderId":600,"symbol":"PERP_BTC_USDC","algoType":"STOP_LOSS","algoStatus":"FILLED","side":"SELL","triggerPrice":49000,"quantity":1,"executedQuantity":1,"executedPrice":49000,"tradeId":700}}"#,
    );
    assert!(!engine.store().filled_stop_groups().unwrap()[0].position_closed);

    position(&mut engine, 3150, 2, 0);
    assert!(!engine.store().filled_stop_groups().unwrap()[0].position_closed);
    position(&mut engine, 3250, 3, 0);
    assert!(engine.store().filled_stop_groups().unwrap()[0].position_closed);
}

#[test]
fn orderly_stop_fill_without_a_trigger_settles_an_acknowledged_group() {
    for (
        terminal_fields,
        before_ack,
        closes_before_report,
        rest_closes,
        undated_first,
        reopen_first,
    ) in [
        (
            r#","symbol":"PERP_BTC_USDC","side":"SELL","executedQuantity":1,"executedPrice":49000"#,
            false,
            false,
            &[][..],
            false,
            false,
        ),
        ("", false, false, &[], false, false),
        ("", true, false, &[], false, false),
        ("", false, true, &[], false, true),
        ("", true, false, &[0], false, false),
        ("", false, true, &[3200], false, true),
        ("", false, true, &[3000], false, true),
        ("", false, true, &[3000], false, false),
        ("", false, true, &[3000, 3300], false, true),
        (r#","tradeId":700"#, false, true, &[3200], true, true),
    ] {
        let (mut engine, socket, tick) = ready_ticking(ORDER, "[]", POSITIONS);
        for read in requests(&mut engine) {
            let body = support::account_body(&read.url, ORDER, "[]", POSITIONS);
            reply(&mut engine, &read, 200, &body);
        }
        engine.handle(
            2000.0,
            Event::Command(Command::PlaceOrders {
                command: 1,
                orders: serde_json::from_str(
                    r#"[{"symbol":"BTCUSDC","type":"stop_market","side":"sell","amount":1,"price":49000,"reduceOnly":true}]"#,
                )
                .unwrap(),
            }),
        );
        let post = requests(&mut engine)
            .into_iter()
            .find(|request| {
                request.method == Method::Post && request.url.ends_with("/v1/algo/order")
            })
            .expect("the sized stop reaches the Orderly adapter");
        let terminal = format!(
            r#"{{"topic":"algoexecutionreportv2","ts":3100,"data":{{"algoOrderId":601,"rootAlgoOrderId":600,"algoType":"STOP_LOSS","algoStatus":"FILLED"{terminal_fields}}}}}"#
        );
        let close_and_reopen = |engine: &mut support::Driver| {
            let mut timer = tick;
            let mut poll_at = 3200.0;
            for (index, timestamp) in rest_closes.iter().enumerate() {
                engine.handle(poll_at, Event::TimerFired { timer });
                let poll = actions(engine);
                if index + 1 < rest_closes.len() {
                    (timer, poll_at) = poll
                        .iter()
                        .find_map(|action| match action {
                            Action::SetTimer { timer, at_ms } if *at_ms == poll_at + 2000.0 => {
                                Some((*timer, *at_ms))
                            }
                            _ => None,
                        })
                        .expect("the next account poll");
                }
                let positions = poll
                    .into_iter()
                    .find_map(|action| match action {
                        Action::Http(read) if read.url.ends_with("/v1/positions") => Some(read),
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("position read for REST timestamp {timestamp}"));
                reply(
                    engine,
                    &positions,
                    200,
                    &format!(
                        r#"{{"success":true,"timestamp":{timestamp},"data":{{"rows":[],"total_collateral_value":10000,"free_collateral":10000}}}}"#
                    ),
                );
                assert!(engine.store().positions_complete());
                assert!(engine.store().position("BTCUSDC").is_none());
            }
            for (seq, at, position_qty) in [(1, 3200, 0), (2, 3400, 2)] {
                if (!rest_closes.is_empty() && position_qty == 0)
                    || (closes_before_report && !reopen_first && position_qty != 0)
                {
                    continue;
                }
                ws(
                    engine,
                    socket,
                    &format!(
                        r#"{{"topic":"position","ts":{at},"data":{{"positions":[{{"symbol":"PERP_BTC_USDC","position_qty":{position_qty},"average_open_price":50000,"mark_price":51000,"margin_mode":"CROSS","seq":{seq}}}]}}}}"#
                    ),
                );
            }
        };
        if before_ack {
            ws(&mut engine, socket, &terminal);
            ws(&mut engine, socket, &terminal.replace(r#""ts":3100,"#, ""));
            close_and_reopen(&mut engine);
            assert!(engine.store().filled_stop_groups().is_none());
        }
        reply(
            &mut engine,
            &post,
            200,
            r#"{"success":true,"data":{"order_id":600}}"#,
        );
        ws(
            &mut engine,
            socket,
            r#"{"topic":"algoexecutionreportv2","ts":3000,"data":{"algoOrderId":600,"symbol":"PERP_BTC_USDC","algoType":"POSITIONAL_TP_SL","algoStatus":"FILLED"}}"#,
        );
        let after_ack = actions(&mut engine);
        assert!(after_ack.iter().any(|action| {
            matches!(action, Action::Notice(Notice::CommandDone { command: 1, result }) if result == r#"["600"]"#)
        }));
        if closes_before_report {
            for action in after_ack {
                if let Action::Http(read) = action {
                    let body = support::account_body(&read.url, ORDER, "[]", POSITIONS);
                    reply(&mut engine, &read, 200, &body);
                }
            }
        }
        if !before_ack {
            let _ = engine.take_frame(3000.0);
            assert!(engine.store().filled_stop_groups().is_none());

            for (kind, status, details) in [
                ("STOP_LOSS", "PARTIAL_FILLED", ""),
                ("TAKE_PROFIT", "FILLED", ""),
                ("STOP_LOSS", "FILLED", r#","reduceOnly":false"#),
                ("STOP_LOSS", "FILLED", r#","side":"BUY"#),
                (
                    "STOP_LOSS",
                    "FILLED",
                    r#","executedQuantity":1,"executedPrice":0"#,
                ),
                (
                    "STOP_LOSS",
                    "FILLED",
                    r#","totalExecutedQuantity":2,"averageExecutedPrice":1.7976931348623157e308"#,
                ),
            ] {
                ws(
                    &mut engine,
                    socket,
                    &format!(
                        r#"{{"topic":"algoexecutionreportv2","ts":3000,"data":{{"algoOrderId":602,"rootAlgoOrderId":600,"algoType":"{kind}","algoStatus":"{status}"{details}}}}}"#
                    ),
                );
                assert!(engine.store().filled_stop_groups().is_none());
            }
            let _ = engine.take_frame(3000.0);
            if closes_before_report {
                close_and_reopen(&mut engine);
                let _ = engine.take_frame(3200.0);
            }
            if undated_first {
                let undated = terminal.replace(r#""ts":3100,"#, "");
                ws(&mut engine, socket, &undated);
                assert!(!engine.store().filled_stop_groups().unwrap()[0].position_closed);
                let _ = engine.take_frame(3200.0);
            }
            ws(&mut engine, socket, &terminal);
        }

        assert!(engine.store().order("601").is_none());
        let groups = engine
            .store()
            .filled_stop_groups()
            .expect("terminal group evidence");
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].group_id, "600");
        assert_eq!(groups[0].symbol, "BTCUSDC");
        assert_eq!(groups[0].side, OrderSide::Sell);
        let confirmed = before_ack
            || (closes_before_report
                && (rest_closes.is_empty() || rest_closes.iter().any(|at| *at >= 3100)));
        assert_eq!(
            groups[0].position_closed, confirmed,
            "REST timestamps {rest_closes:?}"
        );
        let frame = engine.take_frame(3100.0).expect("native order wake");
        assert!(
            safe_cex_engine::wire::sections(frame)
                .any(|(kind, _)| kind == safe_cex_engine::wire::section::ORDERS)
        );
        assert!(safe_cex_engine::wire::fills(frame).unwrap().is_empty());

        if !before_ack && !closes_before_report {
            close_and_reopen(&mut engine);
        }
        if closes_before_report && !reopen_first {
            ws(
                &mut engine,
                socket,
                r#"{"topic":"position","ts":3300,"data":{"positions":[{"symbol":"PERP_BTC_USDC","position_qty":2,"average_open_price":50000,"mark_price":51000,"margin_mode":"CROSS","seq":2}]}}"#,
            );
        }
        assert_eq!(
            engine.store().filled_stop_groups().unwrap()[0].position_closed,
            confirmed || !closes_before_report
        );
        assert_eq!(engine.store().position("BTCUSDC").unwrap().contracts, 2.0);
    }
}
