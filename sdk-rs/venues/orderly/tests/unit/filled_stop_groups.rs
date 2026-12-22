#[path = "../support/mod.rs"]
mod support;

use safe_cex_engine::model::OrderSide;
use safe_cex_engine::{Action, Command, Event, Method, Notice};
use support::{ORDER, POSITIONS, actions, ready_ticking, ready_with, reply, requests, ws};

fn stream_position(
    engine: &mut support::Driver,
    socket: safe_cex_engine::SocketId,
    at: u64,
    qty: u8,
    seq: u64,
) {
    ws(
        engine,
        socket,
        &format!(
            r#"{{"topic":"position","ts":{at},"data":{{"positions":[{{"symbol":"PERP_BTC_USDC","position_qty":{qty},"average_open_price":50000,"mark_price":51000,"margin_mode":"CROSS","seq":{seq}}}]}}}}"#
        ),
    );
}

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
    stream_position(&mut engine, socket, 3200, 0, 1);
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
    stream_position(&mut engine, socket, 3200, 0, 1);
    let groups = engine.store().filled_stop_groups().unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].group_id, "500");
}

#[test]
fn orderly_stop_fill_retains_unsettled_children_and_suppresses_retired_replays() {
    for (settled, delivered) in [(false, true), (true, true), (true, false)] {
        let (mut engine, socket) = ready_with(ORDER, "[]", POSITIONS);
        let trade = r#"{"topic":"algoexecutionreportv2","ts":3100,"data":{"algoOrderId":601,"rootAlgoOrderId":600,"symbol":"PERP_BTC_USDC","algoType":"STOP_LOSS","algoStatus":"FILLED","side":"SELL","triggerPrice":49000,"quantity":1,"executedQuantity":1,"executedPrice":49000,"tradeId":700}}"#;
        let trade_and_match = trade.replace(r#""tradeId":700"#, r#""tradeId":700,"match_id":701"#);
        if delivered {
            ws(&mut engine, socket, trade);
            ws(&mut engine, socket, &trade_and_match);
            let frame = engine.take_frame(3100.0).unwrap();
            assert_eq!(safe_cex_engine::wire::fills(frame).unwrap().len(), 1);
        } else {
            let sparse = trade.replace(
                r#","triggerPrice":49000,"quantity":1,"executedQuantity":1,"executedPrice":49000"#,
                "",
            );
            ws(&mut engine, socket, &sparse);
        }

        if settled {
            assert!(engine.store().loaded().orders);
            assert!(!engine.store().loaded().orders_stale);
            stream_position(&mut engine, socket, 3200, 0, 1);
            assert_eq!(
                engine.store().filled_stop_groups().unwrap()[0].group_id,
                "600"
            );
        }
        for group in 1000..1256 {
            let child = group + 1000;
            ws(
                &mut engine,
                socket,
                &format!(
                    r#"{{"topic":"algoexecutionreportv2","ts":3300,"data":{{"algoOrderId":{child},"rootAlgoOrderId":{group},"symbol":"PERP_BTC_USDC","algoType":"STOP_LOSS","algoStatus":"FILLED","side":"SELL"}}}}"#
                ),
            );
        }
        if !settled {
            // Every later delivery has a different primary key from the original stop.
            for trade in 3000..7096 {
                ws(
                    &mut engine,
                    socket,
                    &format!(
                        r#"{{"topic":"executionreport","ts":3150,"data":{{"orderId":9007199254740993,"symbol":"PERP_BTC_USDC","type":"LIMIT","side":"BUY","status":"PARTIAL_FILLED","price":50000,"quantity":5000,"executedQuantity":1,"executedPrice":100,"tradeId":{trade}}}}}"#
                    ),
                );
                let frame = engine.take_frame(3150.0).unwrap();
                assert_eq!(safe_cex_engine::wire::fills(frame).unwrap().len(), 1);
            }
            stream_position(&mut engine, socket, 3200, 0, 1);
            assert_eq!(
                engine.store().filled_stop_groups().unwrap()[0].group_id,
                "600"
            );
        }
        // The resident may read the closure after the delivery history retires.
        let groups = engine.store().filled_stop_groups().unwrap();
        assert!(groups.iter().any(|group| group.group_id == "600"));

        let _ = engine.take_frame(3400.0);
        ws(&mut engine, socket, trade);
        ws(&mut engine, socket, &trade_and_match);
        let match_only = trade.replace(r#""tradeId":700"#, r#""match_id":701"#);
        ws(&mut engine, socket, &match_only);
        if settled && delivered {
            // Ordinarily a different trade could deliver. This child's history is retired.
            let unknown = trade.replace(r#""tradeId":700"#, r#""tradeId":799"#);
            ws(&mut engine, socket, &unknown);
        }
        let fill_count = engine.take_frame(3400.0).map_or(0, |frame| {
            safe_cex_engine::wire::fills(frame).unwrap().len()
        });
        assert_eq!(fill_count, usize::from(!delivered));
    }
}

#[test]
fn orderly_stop_fill_requires_consistent_terminal_evidence() {
    use Step::{
        Ack, CachedPartial, Check, DistinctMatchAndTrade, DropChild, Fill, MatchAndTrade,
        MatchOnly, MoreTerminalDeliveries, OrdinaryFill, Poll, Position, Snapshot, Unkeyed,
    };
    #[derive(Clone, Copy)]
    enum Step {
        Ack,
        Fill(u64, &'static str),
        Unkeyed(u64, &'static str),
        MatchOnly(u64, &'static str),
        MatchAndTrade(u64, &'static str),
        DistinctMatchAndTrade(u64, &'static str),
        CachedPartial,
        DropChild,
        OrdinaryFill(u8, &'static str),
        MoreTerminalDeliveries(usize),
        Poll,
        Snapshot(u64),
        Position(u64, u8),
        Check(bool),
    }

    let sparse = r#""#;
    let mapped = r#","triggerPrice":49000,"quantity":1,"executedQuantity":1,"executedPrice":49000"#;
    let mapped_cumulative = r#","triggerPrice":49000,"quantity":1,"totalExecutedQuantity":1,"averageExecutedPrice":49000"#;
    let partial = r#","quantity":1,"totalExecutedQuantity":0.25,"averageExecutedPrice":49000"#;
    let mapped_partial = r#","triggerPrice":49000,"quantity":1,"totalExecutedQuantity":0.25,"averageExecutedPrice":49000"#;
    let inconsistent_aliases = r#","quantity":1,"totalExecutedQuantity":1,"executed":0.25"#;
    let cases: &[(&str, &[Step], bool, usize)] = &[
        (
            "dated replay during poll",
            &[
                Ack,
                Fill(3100, sparse),
                Poll,
                Fill(3100, sparse),
                Snapshot(3200),
                Position(3400, 2),
            ],
            true,
            0,
        ),
        (
            "undated replay during poll",
            &[
                Ack,
                Fill(3100, sparse),
                Poll,
                Fill(0, sparse),
                Snapshot(3200),
                Position(3400, 2),
            ],
            true,
            0,
        ),
        (
            "first execution invalidates an older poll",
            &[
                Ack,
                Poll,
                Fill(3100, sparse),
                Snapshot(3200),
                Position(3400, 2),
            ],
            false,
            0,
        ),
        (
            "sparse to mapped replay during poll",
            &[
                Ack,
                Unkeyed(3100, sparse),
                Poll,
                Fill(3100, mapped),
                Snapshot(3200),
                Position(3400, 2),
            ],
            true,
            1,
        ),
        (
            "a replay can add a trade ID to the same match during the poll",
            &[
                Ack,
                MatchOnly(0, sparse),
                Poll,
                MatchAndTrade(3100, mapped),
                Snapshot(3200),
                Position(3400, 2),
            ],
            true,
            1,
        ),
        (
            "either native ID deduplicates public delivery",
            &[
                Ack,
                Position(3200, 0),
                Position(3400, 2),
                MatchOnly(0, mapped_cumulative),
                MatchAndTrade(3100, mapped_cumulative),
                Fill(3100, mapped),
            ],
            true,
            1,
        ),
        (
            "disjoint native IDs do not suppress a distinct delivery",
            &[
                Ack,
                Position(3200, 0),
                Position(3400, 2),
                MatchOnly(3100, mapped),
                DistinctMatchAndTrade(3100, mapped),
            ],
            true,
            2,
        ),
        (
            "a distinct execution does not forget an established alias",
            &[
                Ack,
                Position(3200, 0),
                Position(3400, 2),
                MatchOnly(3100, mapped),
                MatchAndTrade(3100, mapped),
                DistinctMatchAndTrade(3100, mapped),
                Fill(3100, mapped),
            ],
            true,
            2,
        ),
        (
            "a late alias can still name an earlier terminal delivery",
            &[
                Ack,
                Position(3200, 0),
                Position(3400, 2),
                MatchOnly(3100, mapped),
                DistinctMatchAndTrade(3100, mapped),
                MatchAndTrade(3100, mapped),
                Fill(3100, mapped),
            ],
            true,
            2,
        ),
        (
            "terminal match alias survives the old history cap and an in-flight poll",
            &[
                Ack,
                Fill(3100, mapped),
                MatchAndTrade(3100, mapped),
                MoreTerminalDeliveries(8),
                Poll,
                MatchOnly(3100, mapped),
                Snapshot(3200),
                Position(3400, 2),
            ],
            true,
            9,
        ),
        (
            "undated first with stale REST",
            &[
                Ack,
                Fill(0, sparse),
                Poll,
                Snapshot(3000),
                Position(3400, 2),
                Fill(3100, sparse),
            ],
            false,
            0,
        ),
        (
            "dated first with stale REST",
            &[
                Ack,
                Fill(3100, sparse),
                Poll,
                Snapshot(3000),
                Position(3400, 2),
                Fill(0, sparse),
            ],
            false,
            0,
        ),
        (
            "undated first with fresh REST",
            &[
                Ack,
                Fill(0, sparse),
                Poll,
                Snapshot(3200),
                Position(3400, 2),
                Check(false),
                Fill(3100, sparse),
            ],
            true,
            0,
        ),
        (
            "undated stream remains unordered",
            &[Ack, Fill(3100, sparse), Position(0, 0), Position(3400, 2)],
            false,
            0,
        ),
        (
            "undated snapshot remains unordered",
            &[
                Ack,
                Fill(3100, sparse),
                Poll,
                Snapshot(0),
                Position(3400, 2),
            ],
            false,
            0,
        ),
        (
            "undated mapped report with stale stream",
            &[
                Ack,
                Fill(0, mapped),
                Position(3000, 0),
                Position(3400, 2),
                Fill(3100, mapped),
            ],
            false,
            1,
        ),
        (
            "mapped replay confirms a historical close",
            &[
                Ack,
                Position(3200, 0),
                Position(3400, 2),
                Fill(0, mapped),
                Fill(3100, mapped),
                Fill(0, mapped),
            ],
            true,
            1,
        ),
        (
            "refresh tracked flat REST scope",
            &[
                Ack,
                Poll,
                Snapshot(3000),
                Poll,
                Snapshot(3300),
                Position(3400, 2),
                Fill(3100, sparse),
            ],
            true,
            0,
        ),
        (
            "sparse partial declared filled",
            &[
                Ack,
                Fill(3100, partial),
                Position(3200, 0),
                Position(3400, 2),
            ],
            false,
            0,
        ),
        (
            "mapped partial declared filled",
            &[
                Ack,
                Fill(3100, mapped_partial),
                Position(3200, 0),
                Position(3400, 2),
            ],
            false,
            1,
        ),
        (
            "a small remainder is still a partial fill",
            &[
                Ack,
                Fill(
                    3100,
                    r#","quantity":1,"totalExecutedQuantity":0.9999999995"#,
                ),
                Position(3200, 0),
                Position(3400, 2),
            ],
            false,
            0,
        ),
        (
            "sparse total cannot regress behind a cached position stop",
            &[
                CachedPartial,
                Ack,
                Fill(3100, r#","totalExecutedQuantity":0.25"#),
                Position(3200, 0),
                Position(3400, 2),
            ],
            false,
            1,
        ),
        (
            "sparse total cannot regress after the cached row is dropped",
            &[
                CachedPartial,
                Ack,
                DropChild,
                Fill(3100, r#","totalExecutedQuantity":0.25"#),
                Position(3200, 0),
                Position(3400, 2),
            ],
            false,
            1,
        ),
        (
            "ordinary trade and match keys remain independent",
            &[
                Ack,
                OrdinaryFill(10, r#""tradeId":7,"match_id":8,"totalExecutedQuantity":1"#),
                OrdinaryFill(9, r#""tradeId":8,"match_id":8,"totalExecutedQuantity":2"#),
                OrdinaryFill(8, r#""match_id":8,"totalExecutedQuantity":3"#),
                OrdinaryFill(7, r#""match_id":8,"totalExecutedQuantity":4"#),
                Position(3400, 2),
            ],
            false,
            3,
        ),
        (
            "sparse replay cannot hide contradictory quantity",
            &[
                Ack,
                Fill(0, partial),
                Unkeyed(3100, sparse),
                Position(3200, 0),
                Position(3400, 2),
            ],
            false,
            0,
        ),
        (
            "disagreeing cumulative fields cannot prove completion",
            &[
                Ack,
                Fill(3100, inconsistent_aliases),
                Position(3200, 0),
                Position(3400, 2),
            ],
            false,
            0,
        ),
        (
            "contradictory child statuses cannot prove completion",
            &[
                Ack,
                Fill(3100, r#","status":"PARTIAL_FILLED""#),
                Position(3200, 0),
                Position(3400, 2),
            ],
            false,
            0,
        ),
        (
            "stronger timestamp cannot borrow an earlier flat observation",
            &[
                Ack,
                Fill(3100, sparse),
                Fill(3300, sparse),
                Position(3200, 0),
                Position(3400, 2),
            ],
            false,
            0,
        ),
        (
            "terminal evidence before acknowledgement",
            &[
                Fill(0, sparse),
                Fill(3100, sparse),
                Position(3200, 0),
                Position(3400, 2),
                Ack,
            ],
            true,
            0,
        ),
    ];
    let group_settled = |engine: &support::Driver| {
        engine
            .store()
            .filled_stop_groups()
            .is_some_and(|groups| groups.iter().any(|group| group.group_id == "600"))
    };
    for (name, steps, confirmed, expected_fills) in cases {
        let (mut engine, socket, mut timer) = ready_ticking(ORDER, "[]", POSITIONS);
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
            .expect("the stop reaches the native adapter");
        let mut poll_at = 3200.0;
        let mut position_read = None;
        let mut seq = 0;
        let mut fills = 0;
        for step in *steps {
            match *step {
                Ack => {
                    reply(
                        &mut engine,
                        &post,
                        200,
                        r#"{"success":true,"data":{"order_id":600}}"#,
                    );
                    ws(
                        &mut engine,
                        socket,
                        r#"{"topic":"algoexecutionreportv2","ts":2500,"data":{"algoOrderId":600,"symbol":"PERP_BTC_USDC","algoType":"POSITIONAL_TP_SL","algoStatus":"FILLED"}}"#,
                    );
                    let queued = actions(&mut engine);
                    assert!(queued.iter().any(|action| {
                        matches!(action, Action::Notice(Notice::CommandDone { command: 1, result }) if result == r#"["600"]"#)
                    }), "{name}");
                    for action in queued {
                        if let Action::Http(read) = action {
                            let positions = if seq > 0 {
                                POSITIONS.replace(r#""position_qty":1"#, r#""position_qty":2"#)
                            } else {
                                POSITIONS.into()
                            };
                            let body = support::account_body(&read.url, ORDER, "[]", &positions);
                            reply(&mut engine, &read, 200, &body);
                        }
                    }
                }
                Fill(at, details)
                | Unkeyed(at, details)
                | MatchOnly(at, details)
                | MatchAndTrade(at, details)
                | DistinctMatchAndTrade(at, details) => {
                    let identity = match step {
                        Fill(..) => r#","tradeId":700"#,
                        MatchOnly(..) => r#","match_id":701"#,
                        MatchAndTrade(..) => r#","tradeId":700,"match_id":701"#,
                        DistinctMatchAndTrade(..) => r#","tradeId":800,"match_id":702"#,
                        _ => "",
                    };
                    let time = if at == 0 {
                        String::new()
                    } else {
                        format!(r#","ts":{at}"#)
                    };
                    let scope = if details.contains("triggerPrice") {
                        r#","symbol":"PERP_BTC_USDC","side":"SELL""#
                    } else {
                        ""
                    };
                    ws(
                        &mut engine,
                        socket,
                        &format!(
                            r#"{{"topic":"algoexecutionreportv2"{time},"data":{{"algoOrderId":601,"rootAlgoOrderId":600,"algoType":"STOP_LOSS","algoStatus":"FILLED"{identity}{scope}{details}}}}}"#
                        ),
                    );
                }
                MoreTerminalDeliveries(count) => {
                    for offset in 0..count {
                        let trade = 900 + offset;
                        let matched = 1900 + offset;
                        ws(
                            &mut engine,
                            socket,
                            &format!(
                                r#"{{"topic":"algoexecutionreportv2","ts":3100,"data":{{"algoOrderId":601,"rootAlgoOrderId":600,"algoType":"STOP_LOSS","algoStatus":"FILLED","symbol":"PERP_BTC_USDC","side":"SELL","tradeId":{trade},"match_id":{matched}{mapped}}}}}"#
                            ),
                        );
                    }
                }
                CachedPartial => {
                    ws(
                        &mut engine,
                        socket,
                        r#"{"topic":"algoexecutionreportv2","ts":3000,"data":{"algoOrderId":601,"rootAlgoOrderId":600,"algoType":"STOP_LOSS","algoStatus":"PARTIAL_FILLED","symbol":"PERP_BTC_USDC","side":"SELL","type":"CLOSE_POSITION","triggerPrice":49000,"totalExecutedQuantity":0.8,"averageExecutedPrice":49000,"tradeId":699}}"#,
                    );
                    let child = engine.store().order("601").expect("working stop row");
                    assert_eq!(child.amount, 0.0);
                    assert_eq!(child.filled, 0.8);
                }
                DropChild => {
                    engine.store_mut().remove_orders(&["601"]);
                    assert!(engine.store().order("601").is_none(), "{name}");
                }
                OrdinaryFill(seq, fields) => {
                    ws(
                        &mut engine,
                        socket,
                        &format!(
                            r#"{{"topic":"executionreport","ts":3000,"data":{{"orderId":9007199254740993,"symbol":"PERP_BTC_USDC","type":"LIMIT","side":"BUY","status":"PARTIAL_FILLED","price":50000,"quantity":100,"seq":{seq},"executedQuantity":1,"executedPrice":100,"averageExecutedPrice":100,{fields}}}}}"#
                        ),
                    );
                }
                Poll => {
                    engine.handle(poll_at, Event::TimerFired { timer });
                    for action in actions(&mut engine) {
                        match action {
                            Action::SetTimer { timer: next, at_ms }
                                if at_ms == poll_at + 2000.0 =>
                            {
                                timer = next;
                            }
                            Action::Http(read) if read.url.ends_with("/v1/positions") => {
                                position_read = Some(read);
                            }
                            _ => {}
                        }
                    }
                    poll_at += 2000.0;
                    assert!(position_read.is_some(), "{name}");
                }
                Snapshot(at) => {
                    reply(
                        &mut engine,
                        &position_read.take().unwrap(),
                        200,
                        &format!(
                            r#"{{"success":true,"timestamp":{at},"data":{{"rows":[],"total_collateral_value":10000,"free_collateral":10000}}}}"#
                        ),
                    );
                }
                Position(at, qty) => {
                    seq += 1;
                    stream_position(&mut engine, socket, at, qty, seq);
                }
                Check(expected) => assert_eq!(group_settled(&engine), expected, "{name}"),
            }
            if !confirmed {
                assert!(!group_settled(&engine), "{name}");
            }
            if let Some(frame) = engine.take_frame(3400.0) {
                fills += safe_cex_engine::wire::fills(frame).unwrap().len();
            }
        }
        assert_eq!(group_settled(&engine), *confirmed, "{name}");
        assert_eq!(fills, *expected_fills, "{name}");
        assert_eq!(
            engine.store().position("BTCUSDC").unwrap().contracts,
            2.0,
            "{name}"
        );
    }
}

fn settled_stop(engine: &mut support::Driver, socket: safe_cex_engine::SocketId, n: u64, seq: u64) {
    let (group, child, at) = (100_000 + 2 * n, 100_001 + 2 * n, 10_000 + 10 * n);
    ws(
        engine,
        socket,
        &format!(
            r#"{{"topic":"algoexecutionreportv2","ts":{at},"data":{{"algoOrderId":{child},"rootAlgoOrderId":{group},"symbol":"PERP_BTC_USDC","algoType":"STOP_LOSS","algoStatus":"FILLED","side":"SELL","triggerPrice":49000,"quantity":1,"executedQuantity":1,"executedPrice":49000,"tradeId":{child},"match_id":{group}}}}}"#
        ),
    );
    stream_position(engine, socket, at + 5, 0, seq);
    let frame = engine.take_frame(at as f64).unwrap();
    assert_eq!(safe_cex_engine::wire::fills(frame).unwrap().len(), 1);
    assert!(
        engine
            .store()
            .filled_stop_groups()
            .is_some_and(|groups| groups.iter().any(|g| g.group_id == group.to_string()))
    );
}

/// A stop that never settles: undated and unpriced, or delivered while its side stays open.
fn unsettled_stop(
    engine: &mut support::Driver,
    socket: safe_cex_engine::SocketId,
    n: u64,
    delivered: bool,
) {
    let (group, child) = (900_000 + 2 * n, 900_001 + 2 * n);
    let (time, details) = if delivered {
        (
            format!(r#","ts":{}"#, 5_000 + n),
            format!(
                r#","triggerPrice":49000,"quantity":1,"executedQuantity":1,"executedPrice":49000,"tradeId":{child}"#
            ),
        )
    } else {
        (String::new(), String::new())
    };
    ws(
        engine,
        socket,
        &format!(
            r#"{{"topic":"algoexecutionreportv2"{time},"data":{{"algoOrderId":{child},"rootAlgoOrderId":{group},"symbol":"PERP_BTC_USDC","algoType":"STOP_LOSS","algoStatus":"FILLED","side":"SELL"{details}}}}}"#
        ),
    );
}

#[test]
fn orderly_stop_fill_replay_past_the_retirement_window_is_unknown() {
    let trade = r#"{"topic":"algoexecutionreportv2","ts":3100,"data":{"algoOrderId":601,"rootAlgoOrderId":600,"symbol":"PERP_BTC_USDC","algoType":"STOP_LOSS","algoStatus":"FILLED","side":"SELL","triggerPrice":49000,"quantity":1,"executedQuantity":1,"executedPrice":49000,"tradeId":700}}"#;
    let trade_and_match = trade.replace(r#""tradeId":700"#, r#""tradeId":700,"match_id":701"#);
    let match_only = trade.replace(r#""tradeId":700"#, r#""match_id":701"#);
    let distinct = trade.replace(r#""tradeId":700"#, r#""tradeId":799"#);
    let undated = trade.replace(r#""ts":3100,"#, "");
    for settled in [true, false] {
        let (mut engine, socket) = ready_with(ORDER, "[]", POSITIONS);
        ws(&mut engine, socket, trade);
        ws(&mut engine, socket, &trade_and_match);
        let frame = engine.take_frame(3100.0).unwrap();
        assert_eq!(
            safe_cex_engine::wire::fills(frame).unwrap().len(),
            1,
            "settled={settled}"
        );
        let mut seq = 0;
        if settled {
            seq += 1;
            stream_position(&mut engine, socket, 3200, 0, seq);
            // Overflow the retired-child window with ordinary settled stops.
            for n in 0..4_200 {
                seq += 1;
                settled_stop(&mut engine, socket, n, seq);
            }
        } else {
            // Overflow the unsettled-child bound with stops that can never settle.
            for n in 0..300 {
                unsettled_stop(&mut engine, socket, n, true);
            }
        }
        let _ = engine.take_frame(100_000.0);
        let revision = engine.venue().account.positions_revision;
        for replay in [trade, &trade_and_match, &match_only, &distinct, &undated] {
            ws(&mut engine, socket, replay);
        }
        let fills = engine.take_frame(100_000.0).map_or(0, |frame| {
            safe_cex_engine::wire::fills(frame).unwrap().len()
        });
        assert_eq!(fills, 0, "settled={settled}");
        assert_eq!(engine.venue().account.positions_revision, revision);
        assert!(
            !engine
                .store()
                .filled_stop_groups()
                .is_some_and(|groups| groups.iter().any(|g| g.group_id == "600")),
            "settled={settled}"
        );

        // A stop filled after the window still delivers and settles.
        seq += 1;
        settled_stop(&mut engine, socket, 50_000, seq);
    }
}

#[test]
fn orderly_stop_fill_evidence_stays_bounded_in_a_long_lived_account() {
    let (mut engine, socket) = ready_with(ORDER, "[]", POSITIONS);
    for n in 0..5_000 {
        settled_stop(&mut engine, socket, n, n + 1);
        if n % 5 == 0 {
            unsettled_stop(&mut engine, socket, n, n % 2 == 0);
            let _ = engine.take_frame(0.0);
        }
    }
    let (live, retired) = engine.venue().account.stop_evidence_len();
    assert!(live <= 256, "{live} unsettled children retained");
    assert!(retired <= 4096, "{retired} retired children retained");
    let groups = engine.store().filled_stop_groups().unwrap();
    assert!(groups.len() <= 258, "{} published closures", groups.len());
    assert!(
        groups
            .iter()
            .any(|g| g.group_id == (100_000 + 2 * 4_999).to_string())
    );
}

#[test]
fn orderly_stop_fill_distinct_executions_may_report_different_last_quantities() {
    for (second_trade, confirmed) in [(701, true), (700, false)] {
        let (mut engine, socket) = ready_with(ORDER, "[]", POSITIONS);
        for (trade, last) in [(700, "0.4"), (second_trade, "0.6")] {
            ws(
                &mut engine,
                socket,
                &format!(
                    r#"{{"topic":"algoexecutionreportv2","ts":3100,"data":{{"algoOrderId":601,"rootAlgoOrderId":600,"symbol":"PERP_BTC_USDC","algoType":"STOP_LOSS","algoStatus":"FILLED","side":"SELL","triggerPrice":49000,"quantity":1,"executedQuantity":{last},"executedPrice":49000,"tradeId":{trade}}}}}"#
                ),
            );
        }
        stream_position(&mut engine, socket, 3200, 0, 1);
        let settled = engine
            .store()
            .filled_stop_groups()
            .is_some_and(|groups| groups.iter().any(|g| g.group_id == "600"));
        assert_eq!(settled, confirmed, "second trade {second_trade}");
    }
}

#[test]
fn orderly_stop_fill_copies_of_a_later_execution_must_agree() {
    for (third_last, confirmed) in [("0.6", true), ("0.8", false)] {
        let (mut engine, socket) = ready_with(ORDER, "[]", POSITIONS);
        for (trade, last) in [(700, "0.4"), (701, "0.6"), (701, third_last)] {
            ws(
                &mut engine,
                socket,
                &format!(
                    r#"{{"topic":"algoexecutionreportv2","ts":3100,"data":{{"algoOrderId":601,"rootAlgoOrderId":600,"symbol":"PERP_BTC_USDC","algoType":"STOP_LOSS","algoStatus":"FILLED","side":"SELL","triggerPrice":49000,"quantity":1,"executedQuantity":{last},"executedPrice":49000,"tradeId":{trade}}}}}"#
                ),
            );
        }
        stream_position(&mut engine, socket, 3200, 0, 1);
        let settled = engine
            .store()
            .filled_stop_groups()
            .is_some_and(|groups| groups.iter().any(|g| g.group_id == "600"));
        assert_eq!(settled, confirmed, "third last {third_last}");
    }
}

#[test]
fn orderly_stop_fills_settled_by_one_flat_update_all_publish() {
    let (mut engine, socket) = ready_with(ORDER, "[]", POSITIONS);
    for group in [600, 610, 620] {
        let child = group + 1;
        ws(
            &mut engine,
            socket,
            &format!(
                r#"{{"topic":"algoexecutionreportv2","ts":3100,"data":{{"algoOrderId":{child},"rootAlgoOrderId":{group},"symbol":"PERP_BTC_USDC","algoType":"STOP_LOSS","algoStatus":"FILLED","side":"SELL","triggerPrice":49000,"quantity":1,"executedQuantity":1,"executedPrice":49000,"tradeId":{child}}}}}"#
            ),
        );
    }
    stream_position(&mut engine, socket, 3200, 0, 1);
    let published = |engine: &support::Driver| {
        let groups = engine.store().filled_stop_groups().unwrap();
        let mut ids: Vec<_> = groups.iter().map(|g| g.group_id.clone()).collect();
        ids.sort();
        ids
    };
    assert_eq!(published(&engine), ["600", "610", "620"]);
    // A later update on the same flat side keeps every closure that close settled.
    stream_position(&mut engine, socket, 3300, 0, 2);
    assert_eq!(published(&engine), ["600", "610", "620"]);
    // Later settlements on the side retire them, and retirement alone never withdraws them.
    let _ = engine.take_frame(3300.0);
    settled_stop(&mut engine, socket, 0, 3);
    settled_stop(&mut engine, socket, 1, 4);
    assert_eq!(
        published(&engine),
        ["100000", "100002", "600", "610", "620"]
    );
    // The retention window ends them; the side's newest settled stop is still tracked.
    later_position(&mut engine, socket, 11_000, 5);
    assert_eq!(published(&engine), ["100002"]);
}

/// A flat position update delivered after the retired-closure window has passed.
fn later_position(
    engine: &mut support::Driver,
    socket: safe_cex_engine::SocketId,
    at: u64,
    seq: u64,
) {
    engine.handle(
        2000.0 + 10.0 * 60_000.0 + 1.0,
        Event::WsMessage {
            socket,
            text: &format!(
                r#"{{"topic":"position","ts":{at},"data":{{"positions":[{{"symbol":"PERP_BTC_USDC","position_qty":0,"average_open_price":50000,"mark_price":51000,"margin_mode":"CROSS","seq":{seq}}}]}}}}"#
            ),
        },
    );
}

#[test]
fn orderly_stop_fill_settling_after_newer_closes_stays_published() {
    let (mut engine, socket) = ready_with(ORDER, "[]", POSITIONS);
    let leg = |status: &str, at: u64| {
        format!(
            r#"{{"topic":"algoexecutionreportv2","ts":{at},"data":{{"algoOrderId":602,"rootAlgoOrderId":600,"symbol":"PERP_BTC_USDC","algoType":"TAKE_PROFIT","algoStatus":"{status}","side":"SELL","triggerPrice":52000,"quantity":1}}}}"#
        )
    };
    ws(&mut engine, socket, &leg("NEW", 3000));
    assert!(engine.store().order("602").is_some());
    ws(
        &mut engine,
        socket,
        r#"{"topic":"algoexecutionreportv2","ts":3100,"data":{"algoOrderId":601,"rootAlgoOrderId":600,"symbol":"PERP_BTC_USDC","algoType":"STOP_LOSS","algoStatus":"FILLED","side":"SELL","triggerPrice":49000,"quantity":1,"executedQuantity":1,"executedPrice":49000,"tradeId":601}}"#,
    );
    stream_position(&mut engine, socket, 3200, 0, 1);
    let published = |engine: &support::Driver, group: &str| {
        engine
            .store()
            .filled_stop_groups()
            .is_some_and(|groups| groups.iter().any(|g| g.group_id == group))
    };
    let _ = engine.take_frame(3200.0);
    // Two later stops settle at newer closes while group 600's leg still rests.
    settled_stop(&mut engine, socket, 0, 2);
    settled_stop(&mut engine, socket, 1, 3);
    // The leg ends, so group 600 settles after those newer closes were retired.
    ws(&mut engine, socket, &leg("CANCELLED", 10_100));
    stream_position(&mut engine, socket, 10_200, 0, 4);
    assert!(published(&engine, "600"));
    // Later settlements do not withdraw it; the retention window does.
    let _ = engine.take_frame(10_200.0);
    settled_stop(&mut engine, socket, 2, 5);
    settled_stop(&mut engine, socket, 3, 6);
    assert!(published(&engine, "600"));
    later_position(&mut engine, socket, 11_000, 7);
    assert!(!published(&engine, "600"));
}

#[test]
fn orderly_stop_fills_retired_together_keep_the_late_closure() {
    for leg_ends_first in [false, true] {
        let (mut engine, socket) = ready_with(ORDER, "[]", POSITIONS);
        let stop = |group: u64, at: u64| {
            format!(
                r#"{{"topic":"algoexecutionreportv2","ts":{at},"data":{{"algoOrderId":{},"rootAlgoOrderId":{group},"symbol":"PERP_BTC_USDC","algoType":"STOP_LOSS","algoStatus":"FILLED","side":"SELL","triggerPrice":49000,"quantity":1,"executedQuantity":1,"executedPrice":49000,"tradeId":{}}}}}"#,
                group + 1,
                group + 1
            )
        };
        let leg = |status: &str, at: u64| {
            format!(
                r#"{{"topic":"algoexecutionreportv2","ts":{at},"data":{{"algoOrderId":802,"rootAlgoOrderId":800,"symbol":"PERP_BTC_USDC","algoType":"TAKE_PROFIT","algoStatus":"{status}","side":"SELL","triggerPrice":52000,"quantity":1}}}}"#
            )
        };
        ws(&mut engine, socket, &leg("NEW", 3000));
        ws(&mut engine, socket, &stop(800, 3100));
        stream_position(&mut engine, socket, 3200, 0, 1);
        ws(&mut engine, socket, &stop(900, 3300));
        stream_position(&mut engine, socket, 3500, 0, 2);
        if leg_ends_first {
            ws(&mut engine, socket, &leg("CANCELLED", 3550));
            ws(&mut engine, socket, &stop(910, 3600));
        } else {
            ws(&mut engine, socket, &stop(910, 3600));
            ws(&mut engine, socket, &leg("CANCELLED", 3650));
        }
        stream_position(&mut engine, socket, 3700, 0, 3);
        let groups = engine.store().filled_stop_groups().unwrap();
        let mut ids: Vec<_> = groups.iter().map(|g| g.group_id.as_str()).collect();
        ids.sort();
        assert_eq!(
            ids,
            ["800", "900", "910"],
            "leg ends first: {leg_ends_first}"
        );
    }
}
