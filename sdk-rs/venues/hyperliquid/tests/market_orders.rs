//! TEAL-1057: a market order fills what its 5% price cap allows and never rests.
mod support;

use safe_cex_engine::log::{Level, LogEvent};
use safe_cex_engine::model::PlaceOrderOpts;
use safe_cex_engine::{Action, Command, Event, Notice};
use serde_json::{Value, json};
use support::{advance_packet_timers, prepared_now, ready, reply};

const UNFILLED: &str = "Your market order was not filled because there were no orders to match within 5% of the current price. It was cancelled. Try a limit order.";

#[derive(Default)]
struct Trace {
    wires: Vec<Value>,
    done: Option<String>,
    failed: Option<Value>,
    events: Vec<LogEvent>,
    open_orders: usize,
}

fn order(value: Value) -> PlaceOrderOpts {
    serde_json::from_value(value).expect("fixture order")
}

fn market(side: &str) -> PlaceOrderOpts {
    order(json!({"symbol": "BTC-PERP", "type": "market", "side": side, "amount": 2}))
}

/// Places `orders` and answers their one write with `rows`.
fn place(orders: Vec<PlaceOrderOpts>, rows: Value) -> Trace {
    let (mut engine, _) = ready("disabled");
    let command = Command::PlaceOrders {
        command: 77,
        orders,
    };
    engine.handle(2000., Event::Command(command));
    let mut trace = Trace::default();
    let mut actions = prepared_now(&mut engine);
    for _ in 0..12 {
        for action in &actions {
            match action {
                Action::Http(request) if request.url.ends_with("/exchange") => {
                    assert!(trace.wires.is_empty(), "a market order is sent once");
                    let body: Value =
                        serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                    trace.wires = body["action"]["orders"].as_array().unwrap().clone();
                    let body =
                        json!({"status":"ok","response":{"type":"order","data":{"statuses":rows}}});
                    reply(&mut engine, request, 200, &body.to_string());
                }
                Action::Notice(Notice::CommandDone { result, .. }) => {
                    trace.done = Some(result.clone());
                }
                Action::Notice(Notice::CommandFailed { error, .. }) => {
                    trace.failed = Some(serde_json::to_value(error).unwrap());
                }
                Action::Notice(Notice::Event(event)) => trace.events.push(event.clone()),
                _ => {}
            }
        }
        let next = prepared_now(&mut engine);
        actions = advance_packet_timers(&mut engine, next, 4000.);
    }
    trace.open_orders = engine.store().orders().len();
    trace
}

fn partial_notices(trace: &Trace) -> Vec<&str> {
    trace
        .events
        .iter()
        .filter(|event| event.code == "order.partially_filled")
        .map(|event| {
            assert_eq!(event.level, Level::Warn);
            event.message.as_str()
        })
        .collect()
}

#[test]
fn every_market_shape_is_immediate_or_cancel_and_limits_are_not() {
    let filled = |size: &str| json!({"filled":{"oid":1,"totalSz":size,"avgPx":"100"}});
    // Tight book: full fill at the unchanged 5% cap, and nothing to report.
    for (side, price) in [("buy", "105"), ("sell", "95")] {
        let trace = place(vec![market(side)], json!([filled("2.0")]));
        assert_eq!(trace.wires[0]["t"]["limit"]["tif"], "Ioc", "{side}");
        assert_eq!(trace.wires[0]["p"], price, "{side}");
        assert_eq!(trace.done.as_deref(), Some(r#"["1"]"#));
        assert!(partial_notices(&trace).is_empty());
        assert_eq!(trace.open_orders, 0);
    }
    let close = order(
        json!({"symbol":"BTC-PERP","type":"market","side":"sell","amount":2,"reduceOnly":true}),
    );
    let trace = place(vec![close], json!([filled("2")]));
    assert_eq!(trace.wires[0]["t"]["limit"]["tif"], "Ioc");
    assert_eq!(trace.wires[0]["r"], true);

    let limit = |extra: Value| {
        let mut row =
            json!({"symbol":"BTC-PERP","type":"limit","side":"buy","amount":2,"price":50});
        row.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        order(row)
    };
    for (extra, tif) in [
        (json!({}), "Gtc"),
        (json!({"timeInForce":"PostOnly"}), "Alo"),
    ] {
        let trace = place(vec![limit(extra)], json!([{"resting":{"oid":1}}]));
        assert_eq!(trace.wires[0]["t"]["limit"]["tif"], tif);
        assert_eq!(trace.open_orders, 1);
    }
}

#[test]
fn a_wide_spread_that_matches_nothing_fails_in_plain_words_and_leaves_no_order() {
    let venue = "Order could not immediately match against any resting orders. asset=0";
    let trace = place(vec![market("sell")], json!([{"error": venue}]));
    assert!(trace.done.is_none());
    let failed = trace.failed.as_ref().expect("refused");
    assert_eq!(failed["message"], UNFILLED);
    assert_eq!(failed["outcome"], "rejected");
    assert_eq!(trace.open_orders, 0);
    assert!(partial_notices(&trace).is_empty());
}

#[test]
fn a_partial_fill_reports_what_filled_and_rests_nothing() {
    let row = json!({"filled":{"oid":1,"totalSz":"0.5","avgPx":"96"}});
    let trace = place(vec![market("sell")], json!([row]));
    assert_eq!(trace.done.as_deref(), Some(r#"["1"]"#));
    assert_eq!(
        partial_notices(&trace),
        ["Only 0.5 of 2 BTC-PERP was filled by your market sell. The rest was cancelled."]
    );
    let partial = |trace: &Trace| {
        let mut events = trace.events.iter();
        let event = events.find(|event| event.code == "order.partially_filled");
        event.expect("a partial fill").fields.clone()
    };
    assert_eq!(
        partial(&trace),
        [
            ("orderId", "1".into()),
            ("symbol", "BTC-PERP".into()),
            ("side", "sell".into()),
            ("amount", 2.0.into()),
            ("filled", 0.5.into()),
        ]
    );
    assert_eq!(trace.open_orders, 0);

    // A bracket's legs stay with the part that filled (live 2026-12-22).
    let bracket = order(
        json!({"symbol":"BTC-PERP","type":"market","side":"buy","amount":2,"stopLoss":80,"takeProfit":120}),
    );
    let trace = place(
        vec![bracket],
        json!([row, "waitingForTrigger", "waitingForTrigger"]),
    );
    assert_eq!(trace.wires.len(), 3);
    assert_eq!(trace.done.as_deref(), Some(r#"["1"]"#));
    assert_eq!(partial_notices(&trace).len(), 1);
    assert_eq!(partial(&trace)[2], ("side", "buy".into()));
}

#[test]
fn a_fill_row_without_a_size_claims_nothing() {
    let trace = place(vec![market("buy")], json!([{"filled":{"oid":1}}]));
    assert_eq!(trace.done.as_deref(), Some(r#"["1"]"#));
    assert!(partial_notices(&trace).is_empty());
}

fn eth(kind: &str, side: &str, extra: Value) -> PlaceOrderOpts {
    let mut row = json!({"symbol": "ETH-PERP", "type": kind, "side": side});
    row.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    order(row)
}

#[test]
fn an_entry_worth_under_the_minimum_is_refused_before_it_is_sent() {
    // ETH-PERP trades at 200. A market order counts at the market price, not at its 5% cap, and a
    // limit at its own price (both live).
    for (opts, worth, smallest) in [
        (
            eth("market", "buy", json!({"amount": 0.049})),
            "9.80",
            "0.05",
        ),
        (
            eth("market", "sell", json!({"amount": 0.049})),
            "9.80",
            "0.05",
        ),
        (
            eth("limit", "buy", json!({"amount": 0.05, "price": 150})),
            "7.50",
            "0.0667",
        ),
        (
            eth("limit", "sell", json!({"amount": 0.0333, "price": 300})),
            "9.99",
            "0.0334",
        ),
        (
            eth("market", "buy", json!({"amount": 0.049, "stopLoss": 150})),
            "9.80",
            "0.05",
        ),
    ] {
        let trace = place(vec![opts], json!([]));
        assert!(trace.wires.is_empty(), "{worth}: nothing is sent");
        let failed = trace.failed.expect("refused");
        assert_eq!(
            failed["message"],
            format!(
                "This order is worth ${worth}, and Hyperliquid's minimum is $10. The smallest size at this price is {smallest} ETH."
            )
        );
        assert_eq!(failed["outcome"], "notSent");
        assert_eq!(failed["kind"], "invalidInput");
    }
}

#[test]
fn an_order_hyperliquid_may_take_is_sent() {
    let resting = json!([{"resting":{"oid":1}}]);
    for opts in [
        eth("market", "buy", json!({"amount": 0.05})),
        // Worth $9.69 at its cap; filled live.
        eth("market", "sell", json!({"amount": 0.051})),
        eth("limit", "sell", json!({"amount": 0.04, "price": 300})),
        // Hyperliquid lets an order under the minimum close a whole position.
        eth(
            "market",
            "sell",
            json!({"amount": 0.01, "reduceOnly": true}),
        ),
    ] {
        let trace = place(vec![opts], resting.clone());
        assert_eq!(trace.wires.len(), 1, "{:?}", trace.failed);
    }
    let batch = vec![
        eth("limit", "buy", json!({"amount": 0.01, "price": 150})),
        eth("limit", "buy", json!({"amount": 1, "price": 150})),
    ];
    let refused = json!({"error":"Order must have minimum value of $10. asset=1"});
    let trace = place(batch, json!([refused, {"resting":{"oid":2}}]));
    assert_eq!(
        trace.wires.len(),
        2,
        "one order Hyperliquid may take sends both"
    );
}

#[test]
fn an_order_that_may_close_a_position_is_sent() {
    for side in ["buy", "sell"] {
        let (mut engine, _) = ready("disabled");
        let mut position = engine.store().positions()[0].clone();
        position.symbol = "ETH-PERP".into();
        position.side = safe_cex_engine::model::PositionSide::Long;
        position.contracts = 0.04;
        engine.store_mut().set_positions(vec![position]);
        engine.store_mut().reconcile_positions(true);
        let orders = vec![eth("market", side, json!({"amount": 0.04}))];
        engine.handle(
            2000.,
            Event::Command(Command::PlaceOrders {
                command: 77,
                orders,
            }),
        );
        let sent = prepared_now(&mut engine)
            .iter()
            .any(|action| matches!(action, Action::Http(r) if r.url.ends_with("/exchange")));
        assert_eq!(sent, side == "sell", "{side}");
    }
}
