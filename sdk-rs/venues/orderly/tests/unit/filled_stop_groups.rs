#[path = "../support/mod.rs"]
mod support;

use safe_cex_engine::model::OrderSide;
use support::{ORDER, POSITIONS, ready_with, ws};

#[test]
fn orderly_stop_fill_evidence_requires_a_terminal_stop_execution() {
    let (mut engine, socket) = ready_with(ORDER, "[]", POSITIONS);
    for (group, leg, kind, status, filled) in [
        (100, 101, "STOP_LOSS", "PARTIAL_FILLED", 0.5),
        (200, 201, "TAKE_PROFIT", "FILLED", 1.0),
        (300, 301, "STOP_LOSS", "FILLED", 1.0),
    ] {
        ws(
            &mut engine,
            socket,
            &format!(
                r#"{{"topic":"algoexecutionreportv2","ts":3000,"data":{{"algoOrderId":{leg},"rootAlgoOrderId":{group},"symbol":"PERP_BTC_USDC","algoType":"{kind}","algoStatus":"{status}","side":"SELL","triggerPrice":49000,"quantity":1,"totalExecutedQuantity":{filled},"averageExecutedPrice":49000}}}}"#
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
    engine.store_mut().remove_orders(&["301"]);
    let groups = engine.store().filled_stop_groups();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].group_id, "300");
    assert_eq!(groups[0].symbol, "BTCUSDC");
    assert_eq!(groups[0].side, OrderSide::Sell);
}
