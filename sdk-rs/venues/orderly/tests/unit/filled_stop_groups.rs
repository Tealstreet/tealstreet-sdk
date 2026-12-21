#[path = "../support/mod.rs"]
mod support;

use safe_cex_engine::model::OrderSide;
use support::{ORDER, POSITIONS, ready_with, ws};

#[test]
fn orderly_stop_fill_evidence_requires_a_terminal_stop_execution() {
    let (mut engine, socket) = ready_with(ORDER, "[]", POSITIONS);
    let cumulative = r#""totalExecutedQuantity":1,"averageExecutedPrice":49000"#;
    let last_only = r#""executedQuantity":1,"executedPrice":49000,"tradeId":401"#;
    for (group, leg, kind, status, execution) in [
        (100, 101, "STOP_LOSS", "PARTIAL_FILLED", cumulative),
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
