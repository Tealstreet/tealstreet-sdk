mod support;

use safe_cex_engine::model::{OrderStatus, OrderType};
use safe_cex_engine::{Action, PublicFeedPolicy, Store, ingest, test_support::prepared_now};
use serde_json::{Value, json};
use support::{STATE, kind, message, ready, ready_with_policy, reconnect, reply};

const USER: &str = "0x14791697260e4c9a71f18484c9f997b308e59325";

fn trailing_row(trigger: &str) -> Value {
    json!({
        "coin": "BTC", "oid": 71, "side": "A", "limitPx": "90", "sz": "1", "origSz": "1",
        "orderType": "Trailing Stop Market", "isTrigger": true, "triggerPx": trigger,
        "isPositionTpsl": false, "reduceOnly": true, "tif": null, "children": []
    })
}

fn fixed_row(trigger: &str) -> Value {
    json!({
        "coin": "BTC", "oid": 72, "side": "A", "limitPx": "80", "sz": "1", "origSz": "1",
        "orderType": "Stop Market", "isTrigger": true, "triggerPx": trigger,
        "isPositionTpsl": false, "reduceOnly": true, "tif": null, "children": []
    })
}

fn open_orders(user: &str, orders: &[Value]) -> String {
    json!({"channel": "openOrders", "data": {"dex": "ALL_DEXS", "user": user, "orders": orders}})
        .to_string()
}

fn basic_order_update(status: &str) -> String {
    json!({"channel": "orderUpdates", "data": [{"status": status, "order": {
        "coin": "BTC", "oid": 71, "side": "A", "limitPx": "0", "sz": "1", "origSz": "1",
        "reduceOnly": true
    }}]})
    .to_string()
}

#[test]
fn same_order_trailing_trigger_moves_in_the_published_orders_frame() {
    let (mut engine, socket) = ready("disabled");
    let (socket, at) = reconnect(&mut engine, socket, 2000.0);
    let initial_orders = json!([trailing_row("95"), fixed_row("85")]).to_string();
    for action in prepared_now(&mut engine) {
        if let Action::Http(request) = action {
            let body = match kind(&request).as_str() {
                "frontendOpenOrders" => &initial_orders,
                "clearinghouseState" => STATE,
                _ => continue,
            };
            reply(&mut engine, &request, 200, body);
        }
    }
    let mut page_store = Store::default();
    let mut source = ingest::IngestState::default();
    let initial = ingest::parse(engine.take_frame(at + 100.0).unwrap()).unwrap();
    ingest::apply(&mut page_store, &mut source, &initial, true).unwrap();
    assert_eq!(page_store.order("71").unwrap().price, 95.0);
    assert_eq!(page_store.order("72").unwrap().price, 85.0);

    message(
        &mut engine,
        socket,
        at + 200.0,
        &open_orders(USER, &[trailing_row("97"), fixed_row("86")]),
    );
    assert_eq!(engine.store().order("71").unwrap().price, 97.0);
    let update = ingest::parse(engine.take_frame(at + 200.0).unwrap()).unwrap();
    assert!(
        ingest::apply(&mut page_store, &mut source, &update, false)
            .unwrap()
            .orders
    );
    let trailing = page_store.order("71").unwrap();
    assert_eq!(trailing.price, 97.0);
    assert_eq!(trailing.kind, OrderType::TrailingStopLoss);
    assert_eq!(page_store.order("72").unwrap().price, 85.0);
    assert_eq!(page_store.orders().len(), 2);
}

#[test]
fn the_private_snapshot_discovers_native_trails_and_respects_the_order_lifecycle() {
    let (mut engine, socket, subscriptions) =
        ready_with_policy("disabled", PublicFeedPolicy::Disabled);
    let scopes: Vec<_> = subscriptions
        .iter()
        .map(|text| serde_json::from_str::<Value>(text).unwrap())
        .filter(|request| request["subscription"]["type"] == "openOrders")
        .map(|request| request["subscription"]["dex"].clone())
        .collect();
    assert_eq!(scopes, [json!("ALL_DEXS")]);

    let snapshot = open_orders(
        USER,
        &[json!({"oid": 5}), trailing_row("95"), fixed_row("85")],
    );
    message(&mut engine, socket, 2000.0, &basic_order_update("open"));
    message(
        &mut engine,
        socket,
        2100.0,
        &open_orders(
            "0x0000000000000000000000000000000000000000",
            &[trailing_row("95")],
        ),
    );
    assert!(engine.store().order("71").is_none());
    message(&mut engine, socket, 2200.0, &snapshot);
    message(&mut engine, socket, 2300.0, &basic_order_update("open"));
    let trailing = engine.store().order("71").unwrap();
    assert_eq!(trailing.kind, OrderType::TrailingStopLoss);
    assert_eq!(trailing.price, 95.0);
    assert!(engine.store().order("72").is_none());

    engine
        .store_mut()
        .set_order_status("71", OrderStatus::Canceling);
    message(
        &mut engine,
        socket,
        2400.0,
        &open_orders(USER, &[trailing_row("97")]),
    );
    let canceling = engine.store().order("71").unwrap();
    assert_eq!(canceling.status, OrderStatus::Canceling);
    assert_eq!(canceling.price, 95.0);

    message(&mut engine, socket, 2500.0, &basic_order_update("canceled"));
    message(&mut engine, socket, 2600.0, &snapshot);
    assert!(engine.store().order("71").is_none());
}

#[test]
fn an_inflight_orders_read_keeps_the_newer_trailing_price_and_reconciles_other_markets() {
    let (mut engine, socket) = ready("disabled");
    message(
        &mut engine,
        socket,
        1100.0,
        &open_orders(USER, &[trailing_row("95")]),
    );
    let (socket, at) = reconnect(&mut engine, socket, 2000.0);
    let read = prepared_now(&mut engine)
        .into_iter()
        .find_map(|action| match action {
            Action::Http(request) if kind(&request) == "frontendOpenOrders" => Some(request),
            _ => None,
        })
        .expect("reconnect issues an order read");

    message(
        &mut engine,
        socket,
        at + 200.0,
        &open_orders(USER, &[trailing_row("97")]),
    );
    let mut other_market = fixed_row("185");
    other_market["coin"] = json!("ETH");
    let older = json!([trailing_row("95"), other_market]);
    reply(&mut engine, &read, 200, &older.to_string());
    assert_eq!(engine.store().order("71").unwrap().price, 97.0);
    assert_eq!(engine.store().order("72").unwrap().price, 185.0);
}
