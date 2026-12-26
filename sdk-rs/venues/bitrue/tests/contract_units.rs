//! TEAL-1192: Bitrue's `volume` counts whole contracts, whatever a contract holds.
mod support;
use safe_cex_engine::model::*;
use safe_cex_engine::{Command, Method};
use serde_json::{Value, json};
use support::trading::*;

const SYMBOL: &str = "E-BTC-USDT";
/// Contract sizes on Bitrue's public list, from a fraction of a coin to many.
const SIZES: [f64; 9] = [0.0001, 0.001, 0.1, 0.3, 1.0, 3.0, 25.0, 100.0, 1000.0];

/// A held long of `held` contracts on a market of `size` coins each.
fn market(size: f64, held: f64) -> Harness {
    let listed = CONTRACT
        .replace("0.001", &size.to_string())
        .replace("Volume\":10,", "Volume\":1200000,");
    let options = support::Options {
        key: Some("replay-key".into()),
        secret: Some("replay-secret".into()),
        ..Default::default()
    };
    let mut h = Harness::listing(support::engine(options), &listed);
    h.e.store_mut().set_positions(vec![Position {
        id: SYMBOL.into(),
        symbol: SYMBOL.into(),
        side: PositionSide::Long,
        entry_price: 2000.0,
        notional: held * size * 2000.0,
        leverage: 20.0,
        margin_type: Some(MarginType::Cross),
        position_mode: Some(PositionMode::Oneway),
        unrealized_pnl: 0.0,
        realized_pnl: None,
        contracts: held * size,
        liquidation_price: 0.0,
        margin_size: None,
        last_update: None,
    }]);
    h
}
/// The one unsplit body sent for `order` on a market of `size`.
fn sent(size: f64, order: Value) -> Value {
    let mut h = market(size, 500.0);
    let mut row = json!({"symbol": SYMBOL, "price": 1800});
    for (key, value) in order.as_object().unwrap() {
        row[key] = value.clone();
    }
    h.place(&json!([row]).to_string());
    assert!(h.failures.is_empty(), "{size}: {:?}", h.failures);
    let body = body(&h.take(Method::Post, "/fapi/v2/order"));
    let resting = h.e.store().orders().last().unwrap();
    let contracts = row["amount"].as_f64().unwrap().round();
    assert!(
        (resting.amount - contracts * size).abs() < 1e-9,
        "{size}: the row is in coins, {}",
        resting.amount
    );
    let extra = resting.extra.as_ref().unwrap();
    assert_eq!(extra.remaining_native, Some(contracts));
    body
}

#[test]
fn every_order_shape_sends_whole_contracts_on_every_contract_size() {
    let shapes = [
        json!({"type":"limit","side":"buy"}),
        json!({"type":"stop_market","side":"sell","reduceOnly":true}),
        json!({"type":"take_profit_market","side":"sell","reduceOnly":true}),
        json!({"type":"market","side":"sell","reduceOnly":true}),
    ];
    for size in SIZES {
        for shape in &shapes {
            for (asked, volume) in [(1.0, "1"), (40.0, "40"), (130.0, "130"), (2.4, "2")] {
                let mut order = shape.clone();
                order["amount"] = json!(asked);
                assert_eq!(
                    sent(size, order)["volume"],
                    volume,
                    "{size} coins, {asked} contracts: {shape}"
                );
            }
        }
    }
}

#[test]
fn an_opening_market_order_spends_what_its_contracts_are_worth() {
    for (size, contracts, money) in [
        // A third of a contract is added so Bitrue's own rounding down keeps the last one.
        (0.0001, 130.0, 26.0667),
        (0.001, 40.0, 80.6667),
        (1.0, 40.0, 80666.6667),
        (100.0, 1.0, 266666.6667),
    ] {
        let order = json!({"type":"market","side":"buy","amount":contracts});
        let body = sent(size, order);
        assert_eq!(body["amount"], money, "{size} coins, {contracts}");
        assert!(body.get("volume").is_none());
    }
}

#[test]
fn less_than_half_a_contract_is_refused_unsent() {
    for size in SIZES {
        let mut h = market(size, 500.0);
        let order =
            json!([{"symbol":SYMBOL,"type":"limit","side":"buy","amount":0.4,"price":2000}]);
        h.place(&order.to_string());
        assert_eq!(h.writes(), 0, "{size}");
        assert!(h.failed(), "{size}");
    }
}

#[test]
fn an_edit_keeps_or_changes_whole_contracts() {
    let detail = |status: &str| {
        json!({"code":"0","data":[{"orderId":456,"contractName":SYMBOL,"status":status,
            "origQty":40,"executedQty":10,"side":"BUY","type":"LIMIT","action":"OPEN"}]})
        .to_string()
    };
    for size in SIZES {
        // A new total of 70 leaves 60 to place, and no new total leaves the 30 unfilled.
        for (total, volume) in [(Some(70.0), "60"), (None, "30")] {
            let mut h = market(size, 0.0);
            h.order(0.0);
            let mut order = h.e.store().orders()[0].clone();
            h.e.store_mut().remove_orders(&[&order.id]);
            order.id = "456".into();
            order.amount = 40.0 * size;
            order.filled = 10.0 * size;
            order.remaining = 30.0 * size;
            h.e.store_mut().upsert_order(order);
            h.command(Command::AmendOrder {
                command: 7,
                id: "456".into(),
                price: Some(1990.0),
                amount: total,
            });
            let inspect = h.take(Method::Get, "/fapi/v2/order?");
            h.reply(inspect, &detail("PART_FILLED"));
            let cancel = h.take(Method::Post, "/fapi/v2/cancel");
            h.reply(cancel, r#"{"code":"0","data":{"orderId":456}}"#);
            let verify = h.take(Method::Get, "/fapi/v2/order?");
            h.reply(verify, &detail("CANCELED"));
            assert!(h.failures.is_empty(), "{size}: {:?}", h.failures);
            let create = body(&h.take(Method::Post, "/fapi/v2/order"));
            assert_eq!(create["volume"], volume, "{size} coins, {total:?}");
        }
    }
}
