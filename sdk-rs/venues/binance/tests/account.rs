// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
//! Private data and trading against Binance's documented payloads.
use support::Options;
mod support;

use safe_cex_engine::log::code;
use safe_cex_engine::model::{
    MarginType, OrderSide, OrderStatus, OrderType, PlaceOrderOpts, PositionSide, RejectReason,
};
use safe_cex_engine::{Command, Event, Level, Method, Query};

use support::Harness;

/// Native cadence of the venue's recurring account poll; policy scales it.
const POLL_MS: f64 = 3_000.0;

const POSITION_RISK: &str = r#"[{"symbol":"BTCUSDT","positionSide":"BOTH","positionAmt":"0.010","entryPrice":"95000.0","breakEvenPrice":"95010.0","markPrice":"96000.0","unRealizedProfit":"10.00","liquidationPrice":"80000.5","isolatedMargin":"0","notional":"960.0","marginAsset":"USDT","isolatedWallet":"0","initialMargin":"48","maintMargin":"3.8","positionInitialMargin":"48","openOrderInitialMargin":"0","adl":1,"bidNotional":"0","askNotional":"0","updateTime":1720736417660}]"#;
const SYMBOL_CONFIG: &str = r#"[{"symbol":"BTCUSDT","marginType":"CROSSED","isAutoAddMargin":false,"leverage":20,"maxNotionalValue":"$1000000"}]"#;
const ACCOUNT: &str = r#"{"totalInitialMargin":"48","totalWalletBalance":"1000","availableBalance":"952","assets":[{"asset":"USDT","walletBalance":"1000.0","unrealizedProfit":"10.0","marginBalance":"1010.0","maintMargin":"3.8","initialMargin":"48.0","availableBalance":"952.0","updateTime":1625474304765},{"asset":"BTC","walletBalance":"0.0","unrealizedProfit":"0.0","initialMargin":"0","availableBalance":"0"}],"positions":[]}"#;
const OPEN_ORDERS: &str = r#"[{"avgPrice":"0.00000","clientOrderId":"abc","cumQuote":"0","executedQty":"0.001","orderId":8389765519993909000,"origQty":"0.004","origType":"LIMIT","price":"90000","reduceOnly":false,"side":"BUY","positionSide":"BOTH","status":"PARTIALLY_FILLED","stopPrice":"0","closePosition":false,"symbol":"BTCUSDT","time":1579276756075,"timeInForce":"GTC","type":"LIMIT","updateTime":1579276756075,"workingType":"CONTRACT_PRICE","priceProtect":false}]"#;
const OPEN_ALGO_ORDERS: &str = r#"[{"algoId":2146760,"clientAlgoId":"x","algoType":"CONDITIONAL","orderType":"STOP_MARKET","symbol":"BTCUSDT","side":"SELL","positionSide":"BOTH","timeInForce":"GTC","quantity":"0","algoStatus":"NEW","triggerPrice":"85000","price":"0","workingType":"MARK_PRICE","reduceOnly":false,"closePosition":true,"createTime":1750485492076}]"#;

fn credentials() -> Options {
    Options {
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    }
}

/// A private engine with the account loaded and the user stream open.
/// Everything listed and the public sockets open; the account stream still connecting.
fn started_before_the_stream_opens() -> Harness {
    let mut h = Harness::started(credentials());
    h.respond("/fapi/v1/exchangeInfo", 200, support::EXCHANGE_INFO);
    h.respond("/fapi/v1/leverageBracket", 200, r#"[{"symbol":"BTCUSDT","brackets":[{"bracket":1,"initialLeverage":125,"notionalCap":50000}]}]"#);
    h.respond("/fapi/v1/ticker/24hr", 200, support::DAILY);
    h.respond("/fapi/v1/ticker/bookTicker", 200, support::BOOK_TICKERS);
    h.respond("/fapi/v1/premiumIndex", 200, support::PREMIUM);
    h.respond(
        "/fapi/v1/listenKey",
        200,
        r#"{"listenKey":"pqia91ma19a5s61cv6a81va65sdf19v8a65a1a5s61cv6a81va65sdf19v8a65a1"}"#,
    );
    h.respond(
        "/fapi/v1/positionSide/dual",
        200,
        r#"{"dualSidePosition":false}"#,
    );
    h.respond("/fapi/v3/positionRisk", 200, POSITION_RISK);
    h.respond("/fapi/v1/symbolConfig", 200, SYMBOL_CONFIG);
    h.respond("/fapi/v3/account", 200, ACCOUNT);
    h.respond("/fapi/v1/openOrders", 200, OPEN_ORDERS);
    h.respond("/fapi/v1/openAlgoOrders", 200, OPEN_ALGO_ORDERS);
    for path in ["/public/ws", "/market/ws"] {
        let socket = h.socket(path).unwrap();
        h.event(Event::WsOpened { socket });
    }
    h
}

fn ready() -> Harness {
    let mut h = started_before_the_stream_opens();
    let socket = h.socket("/private/ws").unwrap();
    h.event(Event::WsOpened { socket });
    h.answer_open_reads();
    h
}

fn pushed(id: u64) -> String {
    format!(
        r#"{{"e":"ORDER_TRADE_UPDATE","E":1568879465651,"T":1568879465650,"o":{{"s":"BTCUSDT","c":"{id}","S":"SELL","o":"LIMIT","f":"GTC","q":"0.002","p":"97000","ap":"0","sp":"0","x":"NEW","X":"NEW","i":{id},"l":"0","z":"0","L":"0","T":1568879465650,"t":0,"b":"0","a":"0","m":false,"R":false,"wt":"CONTRACT_PRICE","ot":"LIMIT","ps":"BOTH","cp":false,"rp":"0"}}}}"#
    )
}

fn place(h: &mut Harness, command: u32, orders: Vec<PlaceOrderOpts>) {
    h.event(Event::Command(Command::PlaceOrders { command, orders }));
}

fn limit(side: OrderSide, amount: f64, price: f64) -> PlaceOrderOpts {
    PlaceOrderOpts {
        symbol: "BTCUSDT".into(),
        kind: OrderType::Limit,
        side,
        amount,
        price: Some(price),
        trigger_price: None,
        stop_loss: None,
        take_profit: None,
        reduce_only: None,
        time_in_force: None,
        trigger_type: None,
        tp_trigger_type: None,
        sl_trigger_type: None,
        client_order_id: None,
        max_slippage_pct: None,
        bybit_bbo: None,
        bybit_slippage_tolerance_ticks: None,
        implied_volatility: None,
        close: None,
        stp_mode: None,
        attached_stop_scope: None,
        replaces_order_id: None,
    }
}

fn query_of(url: &str) -> Vec<(String, String)> {
    url.split_once('?')
        .map(|(_, q)| q)
        .unwrap_or_default()
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

fn param(url: &str, name: &str) -> Option<String> {
    query_of(url)
        .into_iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v)
}

#[test]
fn private_startup_signs_reads_and_loads_the_account() {
    let mut h = Harness::started(credentials());
    h.respond("/fapi/v1/exchangeInfo", 200, support::EXCHANGE_INFO);
    let brackets = h.take("/fapi/v1/leverageBracket");
    assert_eq!(
        brackets.headers,
        vec![("X-MBX-APIKEY", "api-key".to_owned())]
    );
    let query = query_of(&brackets.url);
    let names: Vec<&str> = query.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(names, ["timestamp", "recvWindow", "signature"]);
    assert_eq!(param(&brackets.url, "timestamp").as_deref(), Some("1000"));
    h.reply(
        brackets.id,
        200,
        "",
        r#"[{"symbol":"BTCUSDT","brackets":[{"bracket":1,"initialLeverage":125}]}]"#,
    );
    assert_eq!(
        h.engine
            .store()
            .market("BTCUSDT")
            .unwrap()
            .limits
            .leverage
            .max,
        125.0
    );

    let h = &mut ready_from(h);
    let store = h.engine.store();
    let private = h.socket("/private/ws").unwrap();
    assert!(
        h.url_of(private).ends_with(
            "?listenKey=pqia91ma19a5s61cv6a81va65sdf19v8a65a1a5s61cv6a81va65sdf19v8a65a1"
        )
    );
    let loaded = store.loaded();
    assert!(
        loaded.balance && loaded.orders && loaded.positions && loaded.markets && loaded.tickers
    );
    assert!(!store.hedged());

    let position = &store.positions()[0];
    assert_eq!(position.id, "BTCUSDT");
    assert_eq!(position.side, PositionSide::Long);
    assert_eq!(position.contracts, 0.01);
    assert_eq!(position.leverage, 20.0);
    assert_eq!(position.margin_type, Some(MarginType::Cross));
    assert_eq!(position.liquidation_price, 80000.5);
    assert_eq!(position.margin_size, Some(48.0));
    // AGT-391 control: linear PnL is already quote-valued, so it is published unchanged with no native coin PnL.
    assert_eq!(position.unrealized_pnl, 10.0);
    assert_eq!(store.public_unrealized_pnl(0), Some(10.0));
    assert_eq!(store.position_output_extras(0).unwrap()[1], None);
    assert_eq!(store.setting("BTCUSDT").unwrap().leverage, 20.0);

    let balance = store.balance();
    assert_eq!(
        (balance.total, balance.free, balance.used, balance.upnl),
        (1000.0, 952.0, 48.0, 10.0)
    );

    let orders = store.orders();
    assert_eq!(orders.len(), 2);
    assert_eq!(orders[0].id, "8389765519993909000");
    assert_eq!(
        (orders[0].amount, orders[0].filled, orders[0].remaining),
        (0.004, 0.001, 0.003)
    );
    assert_eq!(orders[1].id, "2146760");
    assert_eq!(orders[1].kind, OrderType::StopLoss);
    assert_eq!(orders[1].close, Some(true));
}

/// Continue [`ready`]'s startup from a harness that already answered brackets.
fn ready_from(mut h: Harness) -> Harness {
    h.respond("/fapi/v1/ticker/24hr", 200, support::DAILY);
    h.respond("/fapi/v1/ticker/bookTicker", 200, support::BOOK_TICKERS);
    h.respond("/fapi/v1/premiumIndex", 200, support::PREMIUM);
    h.respond(
        "/fapi/v1/listenKey",
        200,
        r#"{"listenKey":"pqia91ma19a5s61cv6a81va65sdf19v8a65a1a5s61cv6a81va65sdf19v8a65a1"}"#,
    );
    h.respond(
        "/fapi/v1/positionSide/dual",
        200,
        r#"{"dualSidePosition":false}"#,
    );
    h.respond("/fapi/v3/positionRisk", 200, POSITION_RISK);
    h.respond("/fapi/v1/symbolConfig", 200, SYMBOL_CONFIG);
    h.respond("/fapi/v3/account", 200, ACCOUNT);
    h.respond("/fapi/v1/openOrders", 200, OPEN_ORDERS);
    h.respond("/fapi/v1/openAlgoOrders", 200, OPEN_ALGO_ORDERS);
    for path in ["/public/ws", "/market/ws", "/private/ws"] {
        let socket = h.socket(path).unwrap();
        h.event(Event::WsOpened { socket });
    }
    h.answer_open_reads();
    h
}

#[test]
fn order_events_drive_the_order_lifecycle_and_report_each_execution() {
    let mut h = ready();
    let new = r#"{"e":"ORDER_TRADE_UPDATE","E":1568879465651,"T":1568879465650,"o":{"s":"BTCUSDT","c":"TEST","S":"SELL","o":"LIMIT","f":"GTC","q":"0.002","p":"97000","ap":"0","sp":"0","x":"NEW","X":"NEW","i":8886774,"l":"0","z":"0","L":"0","T":1568879465650,"t":0,"b":"0","a":"0","m":false,"R":false,"wt":"CONTRACT_PRICE","ot":"LIMIT","ps":"BOTH","cp":false,"rp":"0"}}"#;
    h.message("/private/ws", new);
    let order = h.engine.store().order("8886774").unwrap().clone();
    assert_eq!(
        (order.status, order.side, order.price, order.amount),
        (OrderStatus::Open, OrderSide::Sell, 97000.0, 0.002)
    );
    assert_eq!(order.client_order_id.as_deref(), Some("TEST"));

    let partial = new
        .replace(r#""X":"NEW""#, r#""X":"PARTIALLY_FILLED""#)
        .replace(r#""x":"NEW""#, r#""x":"TRADE""#)
        .replace(
            r#""l":"0","z":"0","L":"0""#,
            r#""l":"0.001","z":"0.001","L":"97000.5""#,
        )
        .replace(r#""ap":"0""#, r#""ap":"96999""#);
    h.message("/private/ws", &partial);
    let order = h.engine.store().order("8886774").unwrap();
    assert_eq!(
        (order.filled, order.remaining, order.status),
        (0.001, 0.001, OrderStatus::Open)
    );
    let frame = h.engine.take_frame(h.now).unwrap().to_vec();
    assert!(contains_section(&frame, 11), "fills go out in the frame");

    let filled = partial
        .replace(r#""X":"PARTIALLY_FILLED""#, r#""X":"FILLED""#)
        .replace(r#""z":"0.001""#, r#""z":"0.002""#)
        .replace(r#""t":0"#, r#""t":1"#);
    h.message("/private/ws", &filled);
    assert_eq!(
        h.engine.store().order("8886774").unwrap().status,
        OrderStatus::Closed
    );

    let rejected = new
        .replace("8886774", "8886775")
        .replace(r#""f":"GTC""#, r#""f":"GTX""#);
    h.message("/private/ws", &rejected);
    h.message(
        "/private/ws",
        &rejected
            .replace(r#""X":"NEW""#, r#""X":"EXPIRED""#)
            .replace(r#""rp":"0""#, r#""rp":"0","r":"GTX_ORDER_REJECT""#),
    );
    let order = h.engine.store().order("8886775").unwrap();
    assert_eq!(order.status, OrderStatus::Canceled);
    assert_eq!(
        order.extra.as_ref().and_then(|e| e.reject_reason),
        Some(RejectReason::PostOnly)
    );

    // Events coalesce into one REST order snapshot ten seconds after the last.
    assert!(!h.has_request("/fapi/v1/openOrders"));
    h.advance(10_000.0);
    assert!(h.has_request("/fapi/v1/openOrders"));
    assert!(h.has_request("/fapi/v1/openAlgoOrders"));
}

fn contains_section(frame: &[u8], kind: u16) -> bool {
    let mut at = 16;
    for _ in 0..u16::from_le_bytes([frame[6], frame[7]]) {
        if u16::from_le_bytes([frame[at], frame[at + 1]]) == kind {
            return true;
        }
        at += 8 + u32::from_le_bytes(frame[at + 4..at + 8].try_into().unwrap()) as usize;
    }
    false
}

#[test]
fn a_stale_position_snapshot_cannot_overwrite_a_newer_stream_event() {
    let mut h = ready();
    let update = r#"{"e":"ACCOUNT_UPDATE","E":1564745798939,"T":1564745798938,"a":{"m":"ORDER","B":[],"P":[{"s":"BTCUSDT","pa":"0.015","ep":"95500.0","cr":"0","up":"20.0","mt":"cross","iw":"0","ps":"BOTH"}]}}"#;
    // The first event repairs at once; the second lands while that read is out.
    h.message("/private/ws", update);
    let risk = h.take("/fapi/v3/positionRisk");
    let config = h.take("/fapi/v1/symbolConfig");
    h.message(
        "/private/ws",
        &update.replace(r#""pa":"0.015""#, r#""pa":"0.020""#),
    );
    assert_eq!(h.engine.store().positions()[0].contracts, 0.02);
    h.reply(risk.id, 200, "", POSITION_RISK);
    h.reply(config.id, 200, "", SYMBOL_CONFIG);
    let position = &h.engine.store().positions()[0];
    assert_eq!(
        position.contracts, 0.02,
        "the older REST snapshot was discarded"
    );
    assert_eq!(
        position.leverage, 20.0,
        "leverage kept from the last snapshot"
    );

    // A fresh repair follows within the throttle window.
    assert!(!h.has_request("/fapi/v3/positionRisk"));
    h.advance(10_000.0);
    assert!(h.has_request("/fapi/v3/positionRisk"));

    let close = update.replace(r#""pa":"0.015""#, r#""pa":"0""#);
    h.message("/private/ws", &close);
    assert!(h.engine.store().positions().is_empty());
}

fn conditional(trigger: f64, price: Option<f64>) -> PlaceOrderOpts {
    let mut opts = limit(OrderSide::Buy, 0.012, 90000.0);
    opts.kind = OrderType::Conditional;
    opts.trigger_price = Some(trigger);
    opts.price = price;
    opts
}

// Live: /fapi/v1/order answered STOP_MARKET with -4120, use the Algo Order API.
#[test]
fn a_conditional_goes_to_the_algo_endpoint_in_both_forms() {
    let mut h = ready();
    let mark = h.engine.store().ticker("BTCUSDT").unwrap().mark;
    for (command, trigger, price, kind) in [
        (7, mark * 1.1, None, "STOP_MARKET"),
        (8, mark * 1.1, Some(mark * 1.2), "STOP"),
        (9, mark * 0.9, None, "TAKE_PROFIT_MARKET"),
        (10, mark * 0.9, Some(mark * 0.8), "TAKE_PROFIT"),
    ] {
        place(&mut h, command, vec![conditional(trigger, price)]);
        assert!(!h.has_request("/fapi/v1/order?"));
        let sent = h.take("/fapi/v1/algoOrder");
        let q = query_of(&sent.url);
        let get = |name: &str| q.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
        assert_eq!(get("type"), Some(kind));
        assert_eq!(get("algoType"), Some("CONDITIONAL"));
        assert!(get("triggerPrice").is_some());
        assert_eq!(get("price").is_some(), price.is_some());
        assert_eq!(get("timeInForce").is_some(), price.is_some());
        h.reply(sent.id, 200, "", r#"{"algoId":1,"clientAlgoId":"x"}"#);
    }
}

#[test]
fn places_regular_orders_then_bracket_stops_in_sequence() {
    let mut h = ready();
    let mut entry = limit(OrderSide::Buy, 0.0123, 90000.04);
    entry.stop_loss = Some(85000.0);
    entry.take_profit = Some(99000.0);
    place(&mut h, 7, vec![entry]);

    let order = h.take("/fapi/v1/order");
    assert_eq!(order.method, Method::Post);
    let q = query_of(&order.url);
    let get = |name: &str| q.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
    assert_eq!(get("symbol"), Some("BTCUSDT"));
    assert_eq!(get("positionSide"), Some("BOTH"));
    assert_eq!(get("side"), Some("BUY"));
    assert_eq!(get("type"), Some("LIMIT"));
    assert_eq!(get("quantity"), Some("0.012"));
    assert_eq!(get("price"), Some("90000"));
    assert_eq!(get("timeInForce"), Some("GTC"));
    assert!(get("newClientOrderId").unwrap().starts_with("x-s3vFFRQp"));
    assert!(
        !h.has_request("/fapi/v1/algoOrder"),
        "stops wait for the entry"
    );

    h.reply(
        order.id,
        200,
        "",
        r#"{"orderId":22542179,"symbol":"BTCUSDT","status":"NEW"}"#,
    );
    let stop = h.take("/fapi/v1/algoOrder");
    assert_eq!(param(&stop.url, "type").as_deref(), Some("STOP_MARKET"));
    assert_eq!(param(&stop.url, "side").as_deref(), Some("SELL"));
    assert_eq!(param(&stop.url, "triggerPrice").as_deref(), Some("85000"));
    assert_eq!(param(&stop.url, "reduceOnly").as_deref(), Some("true"));
    assert_eq!(
        param(&stop.url, "workingType").as_deref(),
        Some("MARK_PRICE")
    );
    h.reply(stop.id, 200, "", r#"{"algoId":2146760,"algoStatus":"NEW"}"#);
    let take_profit = h.take("/fapi/v1/algoOrder");
    assert_eq!(
        param(&take_profit.url, "type").as_deref(),
        Some("TAKE_PROFIT_MARKET")
    );
    assert_eq!(
        param(&take_profit.url, "workingType").as_deref(),
        Some("CONTRACT_PRICE")
    );
    h.reply(take_profit.id, 200, "", r#"{"algoId":2146761}"#);

    assert_eq!(
        h.result(7),
        Some(&Ok(r#"["22542179","2146760","2146761"]"#.to_owned()))
    );
}

#[test]
fn a_rejected_entry_stops_the_bracket_and_reports_the_venue_message() {
    let mut h = ready();
    let mut entry = limit(OrderSide::Buy, 0.01, 90000.0);
    entry.stop_loss = Some(85000.0);
    place(&mut h, 3, vec![entry]);
    let order = h.take("/fapi/v1/order");
    h.reply(
        order.id,
        400,
        "",
        r#"{"code":-2019,"msg":"Margin is insufficient."}"#,
    );
    assert!(!h.has_request("/fapi/v1/algoOrder"));
    assert_eq!(
        h.result(3),
        Some(&Err("Margin is insufficient.".to_owned()))
    );
    assert!(h.logs.iter().any(|m| m == "Margin is insufficient."));
}

#[test]
fn batches_five_orders_per_request() {
    let mut h = ready();
    let orders = (0..6)
        .map(|i| limit(OrderSide::Buy, 0.01, 90000.0 - f64::from(i)))
        .collect();
    place(&mut h, 9, orders);
    let batch = h.take("/fapi/v1/batchOrders");
    let payload = param(&batch.url, "batchOrders").unwrap();
    assert!(
        payload.starts_with("%5B%7B%22symbol%22%3A%22BTCUSDT%22"),
        "{payload}"
    );
    h.reply(batch.id, 200, "", r#"[{"orderId":1},{"orderId":2},{"code":-2019,"msg":"Margin is insufficient."},{"orderId":4},{"orderId":5}]"#);
    let single = h.take("/fapi/v1/order");
    h.reply(single.id, 200, "", r#"{"orderId":6}"#);
    // Both lots still run, but the failed item cannot become whole-command
    // success. The engine retains every accepted native ID in the partial.
    assert_eq!(h.result(9), Some(&Err(r#"{"message":"Margin is insufficient.","partialOrderIds":["1","2","4","5","6"],"partialOrderCount":5}"#.to_owned())));
    let failure = &h.failures.iter().find(|(id, _)| *id == 9).unwrap().1;
    assert_eq!(failure.outcome, None);
    assert_eq!(
        failure.partial.as_ref().unwrap().order_ids,
        ["1", "2", "4", "5", "6"]
    );
}

#[test]
fn an_unhonorable_client_order_id_refuses_the_whole_batch() {
    let mut h = ready();
    let mut first = limit(OrderSide::Buy, 0.01, 90000.0);
    first.client_order_id = Some("ok-id".into());
    let mut second = limit(OrderSide::Buy, 0.01, 89000.0);
    second.client_order_id = Some("not valid!".into());
    place(&mut h, 4, vec![first, second]);
    assert!(h.requests.is_empty());
    assert!(matches!(h.result(4), Some(Err(message)) if message.contains("not valid!")));
}

#[test]
fn a_close_order_replacement_completes_the_placement_successfully() {
    // The conflicting-order cancel is a cancel leg: its ID-less answer must
    // not turn the whole placement into an unknown failure.
    let mut h = ready();
    h.engine.store_mut().update_ticker("BTCUSDT", |ticker| {
        ticker.mark = 95_000.0;
        ticker.last = 95_000.0;
    });
    let mut stop = limit(OrderSide::Sell, 0.0, 86000.0);
    stop.kind = OrderType::StopLoss;
    stop.close = Some(true);
    place(&mut h, 5, vec![stop]);
    let cancel = h.take("/fapi/v1/algoOrder");
    h.reply(
        cancel.id,
        400,
        "",
        r#"{"code":-2011,"msg":"Unknown order sent."}"#,
    );
    let placed = h.take("/fapi/v1/algoOrder");
    h.reply(placed.id, 200, "", r#"{"algoId":2146761}"#);
    assert!(
        matches!(h.result(5), Some(Ok(_))),
        "replacement placement result: {:?}",
        h.result(5)
    );
}

#[test]
fn full_position_stops_replace_the_existing_close_order() {
    let mut h = ready();
    h.engine.store_mut().update_ticker("BTCUSDT", |ticker| {
        ticker.mark = 95_000.0;
        ticker.last = 95_000.0;
    });
    let mut stop = limit(OrderSide::Sell, 0.0, 86000.0);
    stop.kind = OrderType::StopLoss;
    stop.close = Some(true);
    place(&mut h, 5, vec![stop]);
    let cancel = h.take("/fapi/v1/algoOrder");
    assert_eq!(cancel.method, Method::Delete);
    assert_eq!(param(&cancel.url, "algoId").as_deref(), Some("2146760"));
    h.reply(
        cancel.id,
        400,
        "",
        r#"{"code":-2011,"msg":"Unknown order sent."}"#,
    );
    assert_eq!(
        h.engine.store().order("2146760").unwrap().status,
        OrderStatus::Canceled
    );
    let placed = h.take("/fapi/v1/algoOrder");
    assert_eq!(param(&placed.url, "closePosition").as_deref(), Some("true"));
    assert_eq!(param(&placed.url, "quantity"), None);
    assert!(
        !h.logs.iter().any(|m| m.contains("Unknown order")),
        "-2011 is silent"
    );
}

#[test]
fn cancel_all_reports_a_partial_failure_and_only_marks_what_succeeded() {
    let mut h = ready();
    h.event(Event::Command(Command::CancelSymbolOrders {
        command: 11,
        symbol: "BTCUSDT".into(),
    }));
    let regular = h.take("/fapi/v1/allOpenOrders");
    let algo = h.take("/fapi/v1/algoOpenOrders");
    h.reply(
        regular.id,
        200,
        "",
        r#"{"code":200,"msg":"The operation of cancel all open order is done."}"#,
    );
    h.reply(algo.id, 503, "", r#"{"code":-1001,"msg":"Internal error; unable to process your request. Please try again."}"#);
    let store = h.engine.store();
    assert_eq!(
        store.order("8389765519993909000").unwrap().status,
        OrderStatus::Canceled
    );
    assert_eq!(store.order("2146760").unwrap().status, OrderStatus::Open);
    assert_eq!(
        h.result(11),
        Some(&Err(
            "The exchange reply didn’t confirm this change. Check your open orders before trying again."
                .into()
        ))
    );
    let failure = &h.failures.iter().find(|(id, _)| *id == 11).unwrap().1;
    assert_eq!(
        failure.kind,
        Some(safe_cex_engine::ErrorKind::VenueUnavailable)
    );
    assert_eq!(failure.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert_eq!(failure.venue_code.as_deref(), Some("-1001"));
    assert_eq!(
        failure.venue_message.as_deref(),
        Some("Internal error; unable to process your request. Please try again.")
    );
}

#[test]
fn a_limit_amend_modifies_the_order_in_place() {
    let mut h = ready();
    h.event(Event::Command(Command::AmendOrder {
        command: 12,
        id: "8389765519993909000".into(),
        price: Some(91000.0),
        amount: None,
    }));
    let modify = h.take("/fapi/v1/order");
    assert_eq!(modify.method, Method::Put);
    assert_eq!(
        param(&modify.url, "orderId").as_deref(),
        Some("8389765519993909000")
    );
    assert_eq!(param(&modify.url, "price").as_deref(), Some("91000"));
    // The whole size, fills included.
    assert_eq!(param(&modify.url, "quantity").as_deref(), Some("0.004"));
    assert!(!h.has_request("/fapi/v1/order"));
}

/// The stop drag: the cancel lands, the replacement is refused, the stop is gone.
#[test]
fn a_stop_whose_replacement_is_refused_says_the_stop_is_gone() {
    let mut h = ready();
    let id = "8389765519993909000";
    let mut stop = h.engine.store().order(id).unwrap().clone();
    stop.kind = OrderType::StopLoss;
    stop.reduce_only = true;
    stop.trigger_type = Some(safe_cex_engine::model::StopTriggerType::MarkPrice);
    h.engine.store_mut().upsert_order(stop);
    // A buy stop (a short's) sits above the price.
    h.engine
        .store_mut()
        .update_ticker("BTCUSDT", |ticker| ticker.mark = 85_000.0);
    h.event(Event::Command(Command::AmendOrder {
        command: 12,
        id: id.into(),
        price: Some(91000.0),
        amount: None,
    }));
    let cancel = h.take("/fapi/v1/algoOrder");
    h.reply(
        cancel.id,
        200,
        "",
        r#"{"algoId":8389765519993909000,"code":"200","msg":"success"}"#,
    );
    let replacement = h.take("/fapi/v1/algoOrder");
    assert_eq!(replacement.method, Method::Post);
    h.reply(
        replacement.id,
        400,
        "",
        r#"{"code":-2021,"msg":"Order would immediately trigger."}"#,
    );
    // Putting the old stop back is refused too: nothing protects the position now.
    let restore = h.take("/fapi/v1/algoOrder");
    h.reply(
        restore.id,
        400,
        "",
        r#"{"code":-2021,"msg":"Order would immediately trigger."}"#,
    );
    let (_, error) = h
        .failures
        .iter()
        .find(|(id, _)| *id == 12)
        .expect("a failure");
    assert!(
        error.message.contains("BTCUSDT") && error.message.contains("has no stop"),
        "{}",
        error.message
    );
    assert!(error.message.contains("Order would immediately trigger"));
}

/// The limit drag: the venue refuses the move and the order stays where it was.
#[test]
fn a_limit_whose_modify_is_refused_says_the_order_was_not_changed() {
    let mut h = ready();
    let id = "8389765519993909000";
    h.event(Event::Command(Command::AmendOrder {
        command: 12,
        id: id.into(),
        price: Some(91000.0),
        amount: None,
    }));
    let modify = h.take("/fapi/v1/order");
    assert_eq!(modify.method, Method::Put);
    h.reply(
        modify.id,
        400,
        "",
        r#"{"code":-2019,"msg":"Margin is insufficient."}"#,
    );
    assert!(!h.has_request("/fapi/v1/order"));
    let [(12, error)] = h.failures.as_slice() else {
        panic!("{:?}", h.failures);
    };
    assert_eq!(
        error.message,
        "Your BTCUSDT order was not changed: Margin is insufficient."
    );
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
    let order = h.engine.store().order(id).unwrap();
    assert_eq!(order.status, OrderStatus::Open);
    assert_eq!(order.price, 90000.0);
}

#[test]
fn leverage_and_position_mode_update_the_settings_frame() {
    let mut h = ready();
    h.event(Event::Command(Command::SetLeverage {
        command: 13,
        symbol: "BTCUSDT".into(),
        leverage: 500.0,
        side: None,
    }));
    let request = h.take("/fapi/v1/leverage");
    assert_eq!(
        param(&request.url, "leverage").as_deref(),
        Some("125"),
        "clamped to the bracket"
    );
    h.reply(
        request.id,
        200,
        "",
        r#"{"leverage":125,"maxNotionalValue":"50000","symbol":"BTCUSDT"}"#,
    );
    assert_eq!(h.engine.store().setting("BTCUSDT").unwrap().leverage, 125.0);
    assert_eq!(h.engine.store().positions()[0].leverage, 125.0);

    h.event(Event::Command(Command::SetPositionMode {
        command: 14,
        hedged: true,
        symbol: None,
    }));
    assert!(h.requests.is_empty(), "refused while a position is open");
    assert!(matches!(h.result(14), Some(Err(_))));
}

#[test]
fn near_the_weight_limit_background_reads_pause() {
    let mut h = ready();
    // The 3 s health tick refreshes the account once 25 s have passed.
    h.advance(27_000.0);
    let account = h.take("/fapi/v3/account");
    h.reply(account.id, 200, "x-mbx-used-weight-1m: 2000", ACCOUNT);
    h.advance(50_000.0);
    assert!(!h.has_request("/fapi/v3/account"), "paused for a minute");
    h.advance(15_000.0);
    assert!(h.has_request("/fapi/v3/account"));
}

#[test]
fn a_write_limit_keeps_background_pause_when_the_engine_seals_unknown() {
    for (status, headers, body) in [
        (
            429,
            "Retry-After: 60",
            r#"{"code":-1022,"msg":"signature refused"}"#,
        ),
        (
            503,
            "x-mbx-used-weight-1m: 2000",
            r#"{"code":-1022,"msg":"signature refused"}"#,
        ),
        (
            200,
            "x-mbx-used-weight-1m: 2000",
            r#"{"code":-1003,"msg":"rate limited"}"#,
        ),
    ] {
        let mut h = ready();
        place(&mut h, 91, vec![limit(OrderSide::Buy, 1., 100.)]);
        let write = h.take("/fapi/v1/order");
        h.reply(write.id, status, headers, body);
        let error = &h
            .failures
            .iter()
            .find(|(command, _)| *command == 91)
            .unwrap()
            .1;
        assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
        h.advance(50_000.);
        assert!(
            !h.has_request("/fapi/v3/account"),
            "HTTP {status}: background read escaped pause"
        );
        h.advance(15_000.);
        assert!(
            h.has_request("/fapi/v3/account"),
            "HTTP {status}: reads never resumed"
        );
    }
}

#[test]
fn a_silent_socket_is_closed_and_reconnected() {
    let mut h = ready();
    let public = h.socket("/public/ws").unwrap();
    h.advance(19_999.0);
    assert!(
        !h.closed.contains(&public),
        "under twenty seconds of silence is tolerated"
    );
    h.advance(1.0);
    assert!(h.closed.contains(&public));
    h.advance(1_000.0);
    assert_ne!(h.socket("/public/ws"), Some(public), "a new public socket");
    let private = h.socket("/private/ws").unwrap();
    assert!(
        h.sent
            .iter()
            .any(|(s, text)| *s == private && text.contains("LIST_SUBSCRIPTIONS"))
    );
}

#[test]
fn an_expired_listen_key_reconnects_with_a_new_one() {
    let mut h = ready();
    let private = h.socket("/private/ws").unwrap();
    h.message(
        "/private/ws",
        r#"{"e":"listenKeyExpired","E":1576653824250,"listenKey":"old"}"#,
    );
    assert!(h.closed.contains(&private));
    h.advance(1_000.0);
    h.respond("/fapi/v1/listenKey", 200, r#"{"listenKey":"fresh"}"#);
    let socket = h.socket("/private/ws").unwrap();
    assert!(h.url_of(socket).ends_with("?listenKey=fresh"));
    h.event(Event::WsOpened { socket });
    h.advance(10_000.0);
    assert!(
        h.has_request("/fapi/v1/openOrders"),
        "reconnect resyncs orders"
    );
}

#[test]
fn a_reopened_private_stream_reads_positions_at_once() {
    let mut h = ready();
    let private = h.socket("/private/ws").unwrap();
    h.requests.clear();
    h.event(Event::WsClosed {
        socket: private,
        code: 1006,
    });
    h.advance(1_000.0);
    h.respond("/fapi/v1/listenKey", 200, r#"{"listenKey":"fresh"}"#);
    let socket = h.socket("/private/ws").unwrap();
    h.event(Event::WsOpened { socket });
    assert!(
        h.has_request("/fapi/v3/positionRisk"),
        "the gap lost position events"
    );
}

#[test]
fn income_over_a_range_walks_every_page() {
    let mut h = ready();
    h.event(Event::Command(Command::Query {
        command: 21,
        query: Query::Income {
            symbol: None,
            kind: None,
            from_ms: Some(0.0),
            to_ms: Some(1_000.0),
            limit: None,
        },
    }));
    let rows = |range: std::ops::RangeInclusive<u32>| {
        let rows: Vec<String> = range
            .map(|i| format!(r#"{{"symbol":"BTCUSDT","incomeType":"COMMISSION","income":"-0.01","asset":"USDT","info":"","time":{i},"tranId":{i},"tradeId":"{i}"}}"#))
            .collect();
        format!("[{}]", rows.join(","))
    };
    let first = h.take("/fapi/v1/income");
    assert_eq!(param(&first.url, "startTime").as_deref(), Some("0"));
    h.reply(first.id, 200, "", &rows(1..=1000));
    let second = h.take("/fapi/v1/income");
    assert_eq!(param(&second.url, "startTime").as_deref(), Some("1000"));
    h.reply(second.id, 200, "", &rows(1000..=1000));
    let result = h.result(21).unwrap().as_ref().unwrap();
    assert_eq!(result.matches("tranId").count(), 1000);
    assert!(result.starts_with(r#"[{"symbol":"BTCUSDT","incomeType":"COMMISSION","income":-0.01,"asset":"USDT","timestamp":1000"#));
}

#[test]
fn an_error_envelope_in_place_of_a_list_keeps_the_last_snapshot() {
    let mut h = ready();
    h.advance(75_000.0);
    let risk = h.take("/fapi/v3/positionRisk");
    h.reply(risk.id, 200, "", r#"{"code":-1001,"msg":"Internal error"}"#);
    h.respond("/fapi/v1/symbolConfig", 200, SYMBOL_CONFIG);
    assert_eq!(
        h.engine.store().positions().len(),
        1,
        "positions were not wiped"
    );
    assert!(
        h.logs.iter().any(
            |m| m.contains("did not contain the expected list") && m.contains("Internal error")
        )
    );
}

#[test]
fn streamed_lists_arrive_in_chunks() {
    let mut h = Harness::started(credentials());
    let request = h.take("/fapi/v1/exchangeInfo").id;
    h.event(Event::HttpStart {
        request,
        status: 200,
        headers: "",
    });
    for chunk in support::EXCHANGE_INFO.as_bytes().chunks(5) {
        h.event(Event::HttpChunk {
            request,
            data: chunk,
        });
    }
    h.event(Event::HttpEnd { request });
    assert_eq!(h.engine.store().markets().len(), 1);
    assert_eq!(h.engine.store().markets()[0].limits.amount.max, 120.0);
}

#[test]
fn cancellation_missing_from_store_errors_before_any_write() {
    use safe_cex_engine::model::{Order, OrderSide, OrderStatus, OrderType};
    use safe_cex_engine::{Action, Notice};
    let mut h = ready();
    h.engine.store_mut().set_orders(vec![Order {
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
    h.engine.drain_actions().for_each(drop);
    h.engine.handle(
        2000.0,
        Event::Command(Command::CancelOrders {
            command: 991,
            ids: vec!["456".into()],
        }),
    );
    let actions = h.engine.drain_actions().collect::<Vec<_>>();
    assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(
        actions.iter().any(|a| matches!(
            a,
            Action::Notice(Notice::CommandFailed { command: 991, error })
                if error.message.contains("456") && error.message.contains("not found")
                    && error.outcome == Some(safe_cex_engine::Outcome::NotSent)
        )),
        "missing cancellation error: {actions:?}"
    );
    assert_eq!(
        h.engine.store().order("123").unwrap().status,
        OrderStatus::Open
    );
}

// Drive the actual account loop through slow/fast updates, a parked stale callback,
// and a resumed read. Other timers are deliberately not fired.
fn policy_poll_read<V: safe_cex_engine::Venue>(
    engine: &mut safe_cex_engine::Engine<V>,
    now: f64,
    endpoint: &str,
) -> (f64, Vec<safe_cex_engine::HttpRequest>) {
    use safe_cex_engine::{Action, Event};
    engine.drain_actions().for_each(drop);
    engine.handle(
        now,
        Event::PollScaleChanged {
            scale: 60_000.0 / POLL_MS,
        },
    );
    let slow: Vec<_> = engine
        .drain_actions()
        .filter_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
            Action::Http(_) => panic!("policy updates must not issue account reads"),
            _ => None,
        })
        .collect();
    assert_eq!(slow.len(), 1, "exactly one recurring account poll");
    assert_eq!(slow[0].1, now + 60_000.0);
    engine.handle(
        now + 1.0,
        Event::PollScaleChanged {
            scale: 1_500.0 / POLL_MS,
        },
    );
    let fast: Vec<_> = engine
        .drain_actions()
        .filter_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
            _ => None,
        })
        .collect();
    assert_eq!(fast.len(), 1);
    assert_eq!(fast[0].1, now + 1_501.0);
    engine.handle(
        now + 2.0,
        Event::PollScaleChanged {
            scale: f64::INFINITY,
        },
    );
    let paused: Vec<_> = engine.drain_actions().collect();
    assert!(
        paused
            .iter()
            .any(|a| matches!(a, Action::ClearTimer { timer } if *timer == fast[0].0))
    );
    assert!(!paused.iter().any(|a| matches!(a, Action::SetTimer { .. })));
    engine.handle(now + 1_501.0, Event::TimerFired { timer: fast[0].0 });
    assert!(!engine.drain_actions().any(|a| matches!(a, Action::Http(_))));
    engine.handle(
        now + 90_000.0,
        Event::PollScaleChanged {
            scale: 1_500.0 / POLL_MS,
        },
    );
    let resumed: Vec<_> = engine
        .drain_actions()
        .filter_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
            _ => None,
        })
        .collect();
    assert_eq!(resumed.len(), 1);
    assert_eq!(resumed[0].1, now + 91_500.0);
    engine.handle(
        now + 91_500.0,
        Event::TimerFired {
            timer: resumed[0].0,
        },
    );
    let reads: Vec<_> = safe_cex_engine::test_support::prepared_actions(engine, now + 91_500.0)
        .into_iter()
        .filter_map(|a| match a {
            Action::Http(request) => Some(request),
            _ => None,
        })
        .collect();
    assert!(
        reads.iter().any(|r| r.url.contains(endpoint)),
        "actual resumed account HTTP: {reads:?}"
    );
    let completed_at = now + 91_501.0;
    engine.handle(
        completed_at,
        Event::PollScaleChanged {
            scale: f64::INFINITY,
        },
    );
    assert!(
        !engine
            .drain_actions()
            .any(|a| matches!(a, Action::SetTimer { .. }))
    );
    (completed_at, reads)
}

fn policy_poll_after_completion<V: safe_cex_engine::Venue>(
    engine: &mut safe_cex_engine::Engine<V>,
    now: f64,
) {
    use safe_cex_engine::{Action, Event};
    // A response may schedule an ordinary repair/deadline, but the parked poll
    // itself must still be registered and adopt this newest policy.
    engine.drain_actions().for_each(drop);
    engine.handle(
        now,
        Event::PollScaleChanged {
            scale: 30_000.0 / POLL_MS,
        },
    );
    let times: Vec<_> = engine
        .drain_actions()
        .filter_map(|a| match a {
            Action::SetTimer { at_ms, .. } => Some(at_ms),
            _ => None,
        })
        .collect();
    assert_eq!(times, vec![now + 30_000.0]);
}

#[test]
fn recurring_account_poll_obeys_live_policy_and_completion() {
    let mut h = ready();
    let now = h.now;
    let engine = &mut h.engine;
    let (now, mut reads) = policy_poll_read(engine, now, "/fapi/v3/account");
    for _ in 0..12 {
        if reads.is_empty() {
            break;
        }
        for r in reads {
            let body = if r.url.contains("positionRisk") {
                POSITION_RISK
            } else if r.url.contains("symbolConfig") {
                SYMBOL_CONFIG
            } else if r.url.contains("/account") {
                ACCOUNT
            } else {
                "[]"
            };
            engine.handle(
                now,
                safe_cex_engine::Event::HttpResponse {
                    request: r.id,
                    response: safe_cex_engine::Response {
                        status: 200,
                        headers: "",
                        body,
                    },
                },
            );
        }
        reads = safe_cex_engine::test_support::prepared_actions(engine, now)
            .into_iter()
            .filter_map(|a| match a {
                safe_cex_engine::Action::Http(r) => Some(r),
                _ => None,
            })
            .collect();
    }
    assert!(reads.is_empty(), "account cycle must complete");
    policy_poll_after_completion(engine, now);
}

/// Closes the user stream, waits out its retry and answers the listen-key POST.
fn reconnect_private(h: &mut Harness) -> f64 {
    let socket = h.socket("/private/ws").unwrap();
    let before = h.timers.clone();
    h.event(Event::WsClosed { socket, code: 1006 });
    let delay = h
        .timers
        .iter()
        .filter(|t| !before.contains(t))
        .map(|(_, at)| at - h.now)
        .fold(f64::NAN, f64::min);
    h.advance(delay);
    h.respond("/fapi/v1/listenKey", 200, r#"{"listenKey":"fresh"}"#);
    let socket = h.socket("/private/ws").unwrap();
    h.event(Event::WsOpened { socket });
    delay
}

/// TEAL-933: a stop placed elsewhere during the gap is looked for at once, not after the 10 s
/// burst debounce that every order event restarts.
#[test]
fn a_reopened_user_stream_lists_orders_at_once() {
    let mut h = ready();
    assert!(!h.engine.store().loaded().orders_stale);
    reconnect_private(&mut h);
    assert!(h.engine.store().loaded().orders_stale);
    h.respond("/fapi/v1/openOrders", 200, OPEN_ORDERS);
    assert!(h.engine.store().loaded().orders_stale, "stops still out");
    h.respond("/fapi/v1/openAlgoOrders", 200, OPEN_ALGO_ORDERS);
    assert!(!h.engine.store().loaded().orders_stale);
}

/// An order placed between the startup list and the first stream open is pushed to no one, so
/// the open lists at once. That is the whole cost: nothing lists again ten seconds later.
#[test]
fn the_first_stream_open_lists_an_order_placed_before_it() {
    let mut h = started_before_the_stream_opens();
    assert!(h.engine.store().loaded().orders && !h.has_request("/fapi/v1/openOrders"));
    let socket = h.socket("/private/ws").unwrap();
    h.event(Event::WsOpened { socket });
    let placed = OPEN_ORDERS.replacen("8389765519993909000", "9990001", 1);
    assert_ne!(placed, OPEN_ORDERS);
    h.respond("/fapi/v1/openOrders", 200, &placed);
    h.respond("/fapi/v1/openAlgoOrders", 200, OPEN_ALGO_ORDERS);
    assert!(h.engine.store().order("9990001").is_some());
    advance_with_account_replies(&mut h, 15_000.0);
    for path in ["/openOrders", "/openAlgoOrders"] {
        assert_eq!(h.answered_count(path), 2, "{path}");
        assert!(!h.has_request(&format!("/fapi/v1{path}")));
    }
}

/// A burst is one read, yet a new event every few seconds cannot put that read off for good.
#[test]
fn steady_order_events_cannot_postpone_the_list_past_thirty_seconds() {
    let mut h = ready();
    for event in 0..10 {
        assert!(!h.has_request("/fapi/v1/openOrders"), "event {event}");
        h.message("/private/ws", &pushed(9_990_000 + event));
        h.advance(3_000.0);
    }
    assert!(h.has_request("/fapi/v1/openOrders"));
}

/// A list read that was out when an order event's own read fell due may predate the event.
#[test]
fn a_read_due_while_another_is_out_follows_it() {
    let mut h = ready();
    h.message("/private/ws", &pushed(9_990_001));
    h.advance(10_000.0);
    assert!(h.has_request("/fapi/v1/openOrders"));
    h.message("/private/ws", &pushed(9_990_002));
    h.advance(10_000.0);
    let listed = h.answered_count("/openOrders");
    h.respond("/fapi/v1/openOrders", 200, OPEN_ORDERS);
    h.respond("/fapi/v1/openAlgoOrders", 200, OPEN_ALGO_ORDERS);
    assert_eq!(h.answered_count("/openOrders"), listed + 1);
    assert!(h.has_request("/fapi/v1/openOrders"), "{:?}", h.paths());
}

/// A list asked for during the gap proves nothing about it, so another follows.
#[test]
fn a_list_in_flight_at_the_reopen_is_followed_by_another() {
    let mut h = ready();
    reconnect_private(&mut h);
    reconnect_private(&mut h);
    h.respond("/fapi/v1/openOrders", 200, OPEN_ORDERS);
    h.respond("/fapi/v1/openAlgoOrders", 200, OPEN_ALGO_ORDERS);
    assert!(h.engine.store().loaded().orders_stale);
    h.respond("/fapi/v1/openOrders", 200, OPEN_ORDERS);
    h.respond("/fapi/v1/openAlgoOrders", 200, OPEN_ALGO_ORDERS);
    assert!(!h.engine.store().loaded().orders_stale);
}

#[test]
fn a_flapping_user_stream_backs_off_although_each_attempt_opens() {
    let mut h = ready();
    for attempt in 0..6 {
        let nominal = 500.0 * 2f64.powi(attempt);
        let delay = reconnect_private(&mut h);
        assert!(
            (nominal * 0.75..=nominal).contains(&delay),
            "attempt {attempt}: {delay}"
        );
    }
}

#[test]
fn the_user_stream_is_probed_every_five_seconds() {
    let mut h = ready();
    let private = h.socket("/private/ws").unwrap();
    let probes = |h: &Harness| {
        h.sent
            .iter()
            .filter(|(s, t)| *s == private && t == r#"{"id":42,"method":"LIST_SUBSCRIPTIONS"}"#)
            .count()
    };
    h.advance(4_999.0);
    assert_eq!(probes(&h), 0);
    h.advance(1.0);
    assert_eq!(probes(&h), 1);
    h.message("/private/ws", r#"{"result":[],"id":42}"#);
    h.advance(10_000.0);
    assert_eq!(probes(&h), 3);
}

#[test]
fn a_slow_listen_key_post_is_not_a_connect_timeout() {
    let mut h = ready();
    let socket = h.socket("/private/ws").unwrap();
    h.event(Event::WsClosed { socket, code: 1006 });
    h.advance(500.0);
    assert!(h.has_request("/fapi/v1/listenKey"));
    // Slower than the 10 s connect timeout, within the 20 s session bound.
    h.advance(15_000.0);
    h.respond("/fapi/v1/listenKey", 200, r#"{"listenKey":"slow"}"#);
    let pending = h.socket("/private/ws").unwrap();
    assert_ne!(pending, socket);
    h.advance(9_999.0);
    assert!(!h.closed.contains(&pending));
    h.advance(1.0);
    assert!(h.closed.contains(&pending), "an unopened stream expires");
    h.advance(1_000.0);
    assert!(h.has_request("/fapi/v1/listenKey"), "and fetches a new key");
}

fn fills_over(h: &mut Harness, command: u32, days: f64) {
    h.event(Event::Command(Command::Query {
        command,
        query: Query::Fills {
            symbol: Some("BTCUSDT".into()),
            order_id: None,
            from_ms: Some(0.0),
            to_ms: Some(days * 86_400_000.0),
            limit: Some(10),
        },
    }));
}

const TRADE: &str = r#"[{"symbol":"BTCUSDT","id":7,"orderId":8,"side":"BUY","price":"100","qty":"1","realizedPnl":"0","commission":"0.1","commissionAsset":"USDT","time":1000,"positionSide":"BOTH","maker":false}]"#;

/// Pins the exact request sequence of windowed fills: one request per
/// 7-day window, oldest first. Paging refactors keep it.
#[test]
fn windowed_fills_request_sequence_is_pinned() {
    let mut h = ready();
    fills_over(&mut h, 22, 10.0);
    let mut sent = Vec::new();
    for _ in 0..2 {
        let r = h.take("/fapi/v1/userTrades");
        sent.push(
            r.url
                .split_once('?')
                .unwrap()
                .1
                .split('&')
                .filter(|p| {
                    !p.starts_with("timestamp=")
                        && !p.starts_with("signature=")
                        && !p.starts_with("recvWindow=")
                })
                .collect::<Vec<_>>()
                .join("&"),
        );
        h.reply(r.id, 200, "", TRADE);
    }
    assert!(h.result(22).unwrap().is_ok());
    assert_eq!(
        sent,
        [
            "symbol=BTCUSDT&limit=10&startTime=0&endTime=604800000",
            "symbol=BTCUSDT&limit=10&startTime=604800001&endTime=864000000",
        ]
    );
}

#[test]
fn fills_windows_cover_the_last_millisecond_of_the_range() {
    // [0, 7d] then the single millisecond 7d + 1, which the old split dropped.
    let mut h = ready();
    h.event(Event::Command(Command::Query {
        command: 24,
        query: Query::Fills {
            symbol: Some("BTCUSDT".into()),
            order_id: None,
            from_ms: Some(0.0),
            to_ms: Some(604_800_001.0),
            limit: Some(10),
        },
    }));
    let r = h.take("/fapi/v1/userTrades");
    h.reply(r.id, 200, "", "[]");
    let r = h.take("/fapi/v1/userTrades");
    assert_eq!(param(&r.url, "startTime").as_deref(), Some("604800001"));
    assert_eq!(param(&r.url, "endTime").as_deref(), Some("604800001"));
}

/// The shared history owner retains earlier accepted windows after a later
/// actual page failure and marks their missing coverage before completion.
#[test]
fn a_failed_later_fills_window_retains_prior_rows_with_owned_incompleteness() {
    let mut h = ready();
    fills_over(&mut h, 25, 10.0);
    let r = h.take("/fapi/v1/userTrades");
    h.reply(r.id, 200, "", TRADE);
    let r = h.take("/fapi/v1/userTrades");
    h.reply(r.id, 503, "", "unavailable");
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(h.result(25).unwrap().as_ref().unwrap()).unwrap();
    assert_eq!(rows.len(), 1);
    assert!(!h.command_errors.iter().any(|(command, _)| *command == 25));
    assert!(h.events.iter().any(|event| {
        event.code == safe_cex_engine::log::code::HISTORY_INCOMPLETE
            && event
                .fields
                .contains(&("command", safe_cex_engine::Value::Num(25.0)))
    }));
    assert_eq!(h.command_notices, [(25, "incomplete"), (25, "done")]);
}

#[test]
fn trading_failures_carry_the_binance_code_kind_and_outcome() {
    use safe_cex_engine::{ErrorKind, Outcome};
    let cases = [
        (
            400,
            r#"{"code":-2019,"msg":"Margin is insufficient."}"#,
            Some(ErrorKind::InsufficientBalance),
            Outcome::Rejected,
            Some("-2019"),
        ),
        (
            400,
            r#"{"code":-2018,"msg":"Balance is insufficient."}"#,
            Some(ErrorKind::InsufficientBalance),
            Outcome::Rejected,
            Some("-2018"),
        ),
        (
            400,
            r#"{"code":-2028,"msg":"Leverage is smaller than permitted: insufficient margin balance."}"#,
            Some(ErrorKind::InsufficientBalance),
            Outcome::Rejected,
            Some("-2028"),
        ),
        (
            400,
            r#"{"code":-2021,"msg":"Order would immediately trigger."}"#,
            Some(ErrorKind::InvalidInput),
            Outcome::Rejected,
            Some("-2021"),
        ),
        (
            400,
            r#"{"code":-5022,"msg":"Due to the order could not be executed as maker, the Post Only order will be rejected."}"#,
            Some(ErrorKind::Rejected),
            Outcome::Rejected,
            Some("-5022"),
        ),
        (
            400,
            r#"{"code":-5021,"msg":"Due to the order could not be filled immediately, the FOK order has been rejected."}"#,
            Some(ErrorKind::Rejected),
            Outcome::Rejected,
            Some("-5021"),
        ),
        (
            400,
            r#"{"code":-2027,"msg":"Exceeded the maximum allowable position at current leverage."}"#,
            Some(ErrorKind::Rejected),
            Outcome::Rejected,
            Some("-2027"),
        ),
        (
            400,
            r#"{"code":-1111,"msg":"Precision is over the maximum defined for this asset."}"#,
            Some(ErrorKind::InvalidInput),
            Outcome::Rejected,
            Some("-1111"),
        ),
        (
            401,
            r#"{"code":-2015,"msg":"Invalid API-key, IP, or permissions for action."}"#,
            Some(ErrorKind::AuthInvalid),
            Outcome::Rejected,
            Some("-2015"),
        ),
        (
            429,
            r#"{"code":-1003,"msg":"Too many requests."}"#,
            Some(ErrorKind::RateLimited),
            Outcome::Unknown,
            Some("-1003"),
        ),
        (
            503,
            r#"{"code":-1007,"msg":"Timeout waiting for response from backend server. Send status unknown; execution status unknown."}"#,
            Some(ErrorKind::VenueUnavailable),
            Outcome::Unknown,
            Some("-1007"),
        ),
        (
            502,
            "<html>Bad Gateway</html>",
            Some(ErrorKind::VenueUnavailable),
            Outcome::Unknown,
            None,
        ),
        (
            503,
            r#"{"code":-2019,"msg":"Margin is insufficient."}"#,
            Some(ErrorKind::VenueUnavailable),
            Outcome::Unknown,
            Some("-2019"),
        ),
        (
            400,
            r#"{"code":-1000,"msg":"An unknown error occurred while processing the request."}"#,
            None,
            Outcome::Unknown,
            Some("-1000"),
        ),
    ];
    for (status, body, kind, outcome, code) in cases {
        let mut h = ready();
        place(&mut h, 3, vec![limit(OrderSide::Buy, 0.01, 90000.0)]);
        let order = h.take("/fapi/v1/order");
        h.reply(order.id, status, "", body);
        let [(3, error)] = h.failures.as_slice() else {
            panic!("{body}: {:?}", h.failures);
        };
        assert_eq!(
            (error.kind, error.outcome, error.venue_code.as_deref()),
            (kind, Some(outcome), code),
            "{body}"
        );
        assert_eq!(
            h.result(3),
            Some(&Err(error.message.clone())),
            "text is unchanged"
        );
        // -5022 GTX_ORDER_REJECT keeps Binance's words and ends with the post-only reason.
        assert_eq!(
            error.message
                == format!(
                    "Due to the order could not be executed as maker, the Post Only order will be \
                     rejected: {}",
                    safe_cex_engine::error::POST_ONLY_REFUSED
                ),
            code == Some("-5022"),
            "{}",
            error.message
        );
        // -2015 may be the key's IP whitelist, so the user is told what to check.
        assert_eq!(
            error
                .message
                .ends_with(safe_cex_engine::error::IP_WHITELIST_MAYBE_HINT),
            code == Some("-2015"),
            "{}",
            error.message
        );
        if status >= 500 {
            assert_eq!(
                error.message,
                "The exchange reply didn’t confirm this change. Check your open orders before trying again."
            );
            let native: Option<serde_json::Value> = serde_json::from_str(body).ok();
            assert_eq!(
                error.venue_message.as_deref(),
                native
                    .as_ref()
                    .and_then(|row| row.get("msg"))
                    .and_then(serde_json::Value::as_str)
            );
        }
    }

    let mut h = ready();
    place(&mut h, 4, vec![limit(OrderSide::Buy, 0.01, 90000.0)]);
    let order = h.take("/fapi/v1/order");
    h.event(Event::HttpFailed {
        request: order.id,
        error: "connection reset",
    });
    assert_eq!(h.failures[0].1.outcome, Some(Outcome::Unknown));
}

// Keep unrelated balance polls responsive while the position/order fixture
// advances its original total time; their new engine deadlines are real.
fn advance_with_account_replies(h: &mut Harness, ms: f64) {
    let until = h.now + ms;
    while h.now < until {
        h.advance((until - h.now).min(1_000.0));
        while h.has_request("/fapi/v3/account") {
            h.respond("/fapi/v3/account", 200, ACCOUNT);
        }
        // A user-stream reconnect during the wait must finish within its
        // 20 s listenKey session bound, like the account siblings above.
        while h.has_request("/fapi/v1/listenKey") {
            h.respond("/fapi/v1/listenKey", 200, r#"{"listenKey":"renewed"}"#);
        }
    }
}

/// The silent stream reconnects during the wait and asks for the positions again each time.
fn advance_to_position_read(h: &mut Harness, rows: &str) {
    for _ in 0..75 {
        advance_with_account_replies(h, 1_000.0);
        while h.has_request("/fapi/v3/positionRisk") {
            h.respond("/fapi/v3/positionRisk", 200, rows);
            h.respond("/fapi/v1/symbolConfig", 200, SYMBOL_CONFIG);
        }
    }
}

#[test]
fn completeness_zero_size_with_notional_is_not_flat() {
    let mut h = ready();
    advance_to_position_read(
        &mut h,
        &POSITION_RISK.replace("\"positionAmt\":\"0.010\"", "\"positionAmt\":\"0\""),
    );
    let row = h
        .engine
        .store()
        .positions()
        .iter()
        .find(|p| p.symbol == "BTCUSDT")
        .unwrap();
    assert_eq!(row.contracts, 0.0);
    assert_eq!(row.notional, 960.0);
    assert!(!h.engine.store().positions_complete());
}

#[test]
fn completeness_review_zero_size_requires_native_notional() {
    for notional in [None, Some("0")] {
        let mut h = ready();
        let mut row: serde_json::Value = serde_json::from_str(POSITION_RISK).unwrap();
        row[0]["positionAmt"] = serde_json::json!("0");
        match notional {
            Some(value) => row[0]["notional"] = serde_json::json!(value),
            None => {
                row[0].as_object_mut().unwrap().remove("notional");
            }
        }
        advance_to_position_read(&mut h, &row.to_string());
        assert_eq!(h.engine.store().positions_complete(), notional.is_some());
    }
}

#[test]
fn an_unreadable_position_amount_keeps_that_leg_until_a_valid_snapshot_omits_it() {
    let mut h = ready();
    let row = |side: &str, amount: &str| {
        format!(
            r#"{{"symbol":"BTCUSDT","positionSide":"{side}","positionAmt":"{amount}","entryPrice":"95000.0","markPrice":"96000.0","unRealizedProfit":"1","liquidationPrice":"0","isolatedMargin":"0","notional":"960.0","updateTime":1720736417660}}"#
        )
    };
    advance_to_position_read(
        &mut h,
        &format!("[{},{}]", row("LONG", "0.010"), row("SHORT", "-0.020")),
    );
    let short = h.engine.store().position("BTCUSDT:short").unwrap().clone();
    assert_eq!(short.contracts, 0.02);

    advance_to_position_read(
        &mut h,
        &format!(
            "[{},{}]",
            row("LONG", "0.030"),
            row("SHORT", "garbled-amount")
        ),
    );
    let store = h.engine.store();
    assert_eq!(store.position("BTCUSDT:long").unwrap().contracts, 0.03);
    assert_eq!(store.position("BTCUSDT:short"), Some(&short));
    assert!(
        h.logs
            .iter()
            .any(|m| m == "Binance positionRisk row BTCUSDT has an unreadable positionAmt")
    );
    assert!(!h.logs.iter().any(|m| m.contains("garbled-amount")));

    advance_to_position_read(&mut h, &format!("[{}]", row("LONG", "0.030")));
    assert!(h.engine.store().position("BTCUSDT:short").is_none());
    assert_eq!(h.engine.store().positions().len(), 1);
}

#[test]
fn a_malformed_position_row_keeps_its_stored_leg_while_valid_peers_commit() {
    let mut h = ready();
    let row = |side: &str, amount: &str| {
        format!(
            r#"{{"symbol":"BTCUSDT","positionSide":"{side}","positionAmt":"{amount}","entryPrice":"95000.0","markPrice":"96000.0","unRealizedProfit":"1","liquidationPrice":"0","isolatedMargin":"0","notional":"960.0","updateTime":1720736417660}}"#
        )
    };
    advance_to_position_read(
        &mut h,
        &format!("[{},{}]", row("LONG", "0.010"), row("SHORT", "-0.020")),
    );
    let short = h.engine.store().position("BTCUSDT:short").unwrap().clone();
    h.logs.clear();

    let malformed = row("SHORT", "-0.050").replace(r#""entryPrice":"95000.0","#, "");
    advance_to_position_read(&mut h, &format!("[{},{malformed}]", row("LONG", "0.030")));
    let store = h.engine.store();
    assert_eq!(store.position("BTCUSDT:long").unwrap().contracts, 0.03);
    assert_eq!(store.position("BTCUSDT:short"), Some(&short));
    assert!(
        h.logs
            .iter()
            .any(|m| m == "Binance skipped malformed positionRisk row BTCUSDT:short")
    );

    // A row without an identity protects every stored leg but still lets peers commit.
    advance_to_position_read(
        &mut h,
        &format!("[{},{{\"positionAmt\":\"1\"}}]", row("LONG", "0.040")),
    );
    let store = h.engine.store();
    assert_eq!(store.position("BTCUSDT:long").unwrap().contracts, 0.04);
    assert_eq!(store.position("BTCUSDT:short"), Some(&short));
    assert!(
        h.logs
            .iter()
            .any(|m| m == "Binance skipped malformed positionRisk row without an identity")
    );

    advance_to_position_read(&mut h, &format!("[{}]", row("LONG", "0.040")));
    assert!(h.engine.store().position("BTCUSDT:short").is_none());
    assert_eq!(h.engine.store().positions().len(), 1);
}

fn risk_row(side: &str, amount: &str) -> String {
    format!(
        r#"{{"symbol":"BTCUSDT","positionSide":"{side}","positionAmt":"{amount}","entryPrice":"95000.0","markPrice":"96000.0","unRealizedProfit":"1","liquidationPrice":"0","isolatedMargin":"0","notional":"960.0","updateTime":1720736417660}}"#
    )
}

#[test]
fn a_skipped_position_row_with_no_stored_leg_is_an_error_logged_once_until_it_maps() {
    let mut h = ready();
    h.order_read_due();
    h.respond("/fapi/v1/openOrders", 200, OPEN_ORDERS);
    h.respond("/fapi/v1/openAlgoOrders", 200, OPEN_ALGO_ORDERS);
    let malformed = risk_row("SHORT", "-0.050").replace(r#""entryPrice":"95000.0","#, "");
    let message = "Binance skipped malformed positionRisk row BTCUSDT:short";
    advance_to_position_read(
        &mut h,
        &format!("[{},{malformed}]", risk_row("LONG", "0.010")),
    );
    assert!(h.engine.store().position("BTCUSDT:short").is_none());
    assert_eq!(h.errors, [message]);
    // The same skip on the next poll is not reported again.
    advance_to_position_read(
        &mut h,
        &format!("[{},{malformed}]", risk_row("LONG", "0.010")),
    );
    assert_eq!(h.errors.len(), 1);
    assert_eq!(h.logs.iter().filter(|m| *m == message).count(), 1);

    // Once the leg maps, a recurrence is reported again, as a warning over its stored copy.
    let both = format!(
        "[{},{}]",
        risk_row("LONG", "0.010"),
        risk_row("SHORT", "-0.020")
    );
    advance_to_position_read(&mut h, &both);
    advance_to_position_read(
        &mut h,
        &format!("[{},{malformed}]", risk_row("LONG", "0.010")),
    );
    assert_eq!(h.errors.len(), 1);
    assert_eq!(h.logs.iter().filter(|m| *m == message).count(), 2);
}

#[test]
fn a_skipped_position_row_holds_the_startup_snapshot_while_the_catalogue_is_partial() {
    let mut h = Harness::started(credentials());
    let partial =
        support::EXCHANGE_INFO.replacen(r#""symbols":["#, r#""symbols":[{"symbol":1},"#, 1);
    h.respond("/fapi/v1/exchangeInfo", 200, &partial);
    h.respond("/fapi/v1/leverageBracket", 200, "[]");
    h.respond("/fapi/v1/ticker/24hr", 200, support::DAILY);
    h.respond("/fapi/v1/ticker/bookTicker", 200, support::BOOK_TICKERS);
    h.respond("/fapi/v1/premiumIndex", 200, support::PREMIUM);
    let malformed = risk_row("BOTH", "0.050").replace(r#""entryPrice":"95000.0","#, "");
    h.respond("/fapi/v3/positionRisk", 200, &format!("[{malformed}]"));
    h.respond("/fapi/v1/symbolConfig", 200, SYMBOL_CONFIG);
    assert!(!h.engine.store().loaded().positions);
    assert!(h.errors.is_empty());
    // These siblings are outside the malformed-position assertion, but must
    // finish before their own engine deadlines while this test waits 75 s.
    h.respond("/fapi/v3/account", 200, ACCOUNT);
    h.respond(
        "/fapi/v1/positionSide/dual",
        200,
        r#"{"dualSidePosition":false}"#,
    );
    h.respond("/fapi/v1/openOrders", 200, "[]");
    h.respond("/fapi/v1/openAlgoOrders", 200, "[]");

    // Once discovery settles, the row is skipped and, with nothing stored, reported.
    h.advance(1_000.0);
    h.respond("/fapi/v1/exchangeInfo", 200, support::EXCHANGE_INFO);
    // Catalogue refresh starts a new ticker seed. Complete those siblings so
    // discovery remains settled during the original position-refresh wait.
    h.respond("/fapi/v1/ticker/24hr", 200, support::DAILY);
    h.respond("/fapi/v1/ticker/bookTicker", 200, support::BOOK_TICKERS);
    h.respond("/fapi/v1/premiumIndex", 200, support::PREMIUM);
    // A failed position read is tried again within seconds, not at the next interval.
    advance_with_account_replies(&mut h, 5_000.0);
    h.respond("/fapi/v3/positionRisk", 200, &format!("[{malformed}]"));
    h.respond("/fapi/v1/symbolConfig", 200, SYMBOL_CONFIG);
    assert!(h.engine.store().loaded().positions);
    assert_eq!(
        h.errors,
        ["Binance skipped malformed positionRisk row BTCUSDT"]
    );
}

#[test]
fn a_repeated_order_skip_logs_once_until_the_order_maps_again() {
    let mut h = ready();
    let order = |kind: &str| {
        format!(
            r#"[{{"orderId":2,"clientOrderId":"c2","executedQty":"0","origQty":"0.004","price":"89000","reduceOnly":false,"side":"BUY","status":"NEW","stopPrice":"0","closePosition":false,"symbol":"BTCUSDT","timeInForce":"GTC","type":"{kind}","workingType":"CONTRACT_PRICE"}}]"#
        )
    };
    let refresh = |h: &mut Harness, orders: &str| {
        let event = r#"{"e":"ORDER_TRADE_UPDATE","E":1568879465651,"T":1568879465650,"o":{"s":"BTCUSDT","c":"poke","S":"BUY","o":"LIMIT","f":"GTC","q":"0.001","p":"1000","ap":"0","sp":"0","x":"NEW","X":"NEW","i":9000,"l":"0","z":"0","L":"0","T":1568879465650,"t":0,"b":"0","a":"0","m":false,"R":false,"wt":"CONTRACT_PRICE","ot":"LIMIT","ps":"BOTH","cp":false,"rp":"0"}}"#;
        h.message("/private/ws", event);
        h.advance(10_000.0);
        h.respond("/fapi/v1/openOrders", 200, orders);
        h.respond("/fapi/v1/openAlgoOrders", 200, "[]");
    };
    let message = "Binance open order 2 has an unsupported type";
    let count = |h: &Harness| h.logs.iter().filter(|m| *m == message).count();
    refresh(&mut h, &order("FUTURE_KIND"));
    refresh(&mut h, &order("FUTURE_KIND"));
    assert_eq!(count(&h), 1);
    refresh(&mut h, &order("LIMIT"));
    refresh(&mut h, &order("FUTURE_KIND"));
    assert_eq!(count(&h), 2);
}

#[test]
fn an_open_order_of_unsupported_type_keeps_its_stored_copy_until_a_valid_snapshot_omits_it() {
    let mut h = ready();
    let order = |id: u64, kind: &str, price: &str| {
        format!(
            r#"{{"orderId":{id},"clientOrderId":"c{id}","executedQty":"0","origQty":"0.004","price":"{price}","reduceOnly":false,"side":"BUY","status":"NEW","stopPrice":"0","closePosition":false,"symbol":"BTCUSDT","timeInForce":"GTC","type":"{kind}","workingType":"CONTRACT_PRICE"}}"#
        )
    };
    let algo = |id: u64, kind: &str, trigger: &str| {
        format!(
            r#"{{"algoId":{id},"orderType":"{kind}","symbol":"BTCUSDT","side":"SELL","quantity":"0.004","triggerPrice":"{trigger}","workingType":"MARK_PRICE","reduceOnly":true,"closePosition":false}}"#
        )
    };
    let refresh = |h: &mut Harness, orders: &[String], algos: &[String]| {
        // Any private order event schedules the debounced REST order snapshot.
        let event = r#"{"e":"ORDER_TRADE_UPDATE","E":1568879465651,"T":1568879465650,"o":{"s":"BTCUSDT","c":"poke","S":"BUY","o":"LIMIT","f":"GTC","q":"0.001","p":"1000","ap":"0","sp":"0","x":"NEW","X":"NEW","i":9000,"l":"0","z":"0","L":"0","T":1568879465650,"t":0,"b":"0","a":"0","m":false,"R":false,"wt":"CONTRACT_PRICE","ot":"LIMIT","ps":"BOTH","cp":false,"rp":"0"}}"#;
        h.message("/private/ws", event);
        h.advance(10_000.0);
        h.respond(
            "/fapi/v1/openOrders",
            200,
            &format!("[{}]", orders.join(",")),
        );
        h.respond(
            "/fapi/v1/openAlgoOrders",
            200,
            &format!("[{}]", algos.join(",")),
        );
    };
    refresh(
        &mut h,
        &[order(1, "LIMIT", "90000"), order(2, "LIMIT", "89000")],
        &[
            algo(3, "STOP_MARKET", "85000"),
            algo(4, "STOP_MARKET", "84000"),
        ],
    );
    let stored = ["2", "4"].map(|id| h.engine.store().order(id).unwrap().clone());

    refresh(
        &mut h,
        &[order(1, "LIMIT", "90500"), order(2, "FUTURE_KIND", "1")],
        &[algo(3, "STOP_MARKET", "85500"), algo(4, "FUTURE_KIND", "1")],
    );
    let store = h.engine.store();
    assert_eq!(store.order("1").unwrap().price, 90500.0);
    assert_eq!(store.order("3").unwrap().price, 85500.0);
    for row in &stored {
        assert_eq!(store.order(&row.id), Some(row));
    }
    for id in ["2", "4"] {
        let expected = format!("Binance open order {id} has an unsupported type");
        assert!(h.logs.contains(&expected), "{expected}");
    }
    assert!(!h.logs.iter().any(|m| m.contains("FUTURE_KIND")));

    refresh(
        &mut h,
        &[order(1, "LIMIT", "90500")],
        &[algo(3, "STOP_MARKET", "85500")],
    );
    let ids: Vec<_> = h
        .engine
        .store()
        .orders()
        .iter()
        .map(|o| o.id.clone())
        .collect();
    assert_eq!(ids, ["1", "3"]);
}

#[test]
fn listen_key_failures_back_off_from_5s_to_the_60s_cap() {
    let mut h = ready();
    let socket = h.socket("/private/ws").unwrap();
    h.event(Event::WsClosed { socket, code: 1006 });
    h.advance(500.0);
    for delay in [5_000.0, 10_000.0, 20_000.0, 40_000.0, 60_000.0, 60_000.0] {
        h.respond("/fapi/v1/listenKey", 503, "unavailable");
        let sent = h.now;
        assert!(
            h.timers
                .iter()
                .any(|(_, at)| support::jittered(at - sent, delay)),
            "next listen key retry after a jittered {delay} ms"
        );
        h.advance(delay);
        assert!(h.has_request("/fapi/v1/listenKey"));
    }
}

#[test]
fn a_skipped_order_is_an_error_only_when_no_stored_copy_is_kept() {
    let mut h = ready();
    let order = |id: u64, kind: &str| {
        format!(
            r#"{{"orderId":{id},"clientOrderId":"c{id}","executedQty":"0","origQty":"0.004","price":"89000","reduceOnly":false,"side":"BUY","status":"NEW","stopPrice":"0","closePosition":false,"symbol":"BTCUSDT","timeInForce":"GTC","type":"{kind}","workingType":"CONTRACT_PRICE"}}"#
        )
    };
    let refresh = |h: &mut Harness, orders: &[String]| {
        let event = r#"{"e":"ORDER_TRADE_UPDATE","E":1568879465651,"T":1568879465650,"o":{"s":"BTCUSDT","c":"poke","S":"BUY","o":"LIMIT","f":"GTC","q":"0.001","p":"1000","ap":"0","sp":"0","x":"NEW","X":"NEW","i":9000,"l":"0","z":"0","L":"0","T":1568879465650,"t":0,"b":"0","a":"0","m":false,"R":false,"wt":"CONTRACT_PRICE","ot":"LIMIT","ps":"BOTH","cp":false,"rp":"0"}}"#;
        h.message("/private/ws", event);
        advance_with_account_replies(h, 10_000.0);
        h.respond(
            "/fapi/v1/openOrders",
            200,
            &format!("[{}]", orders.join(",")),
        );
        h.respond("/fapi/v1/openAlgoOrders", 200, "[]");
    };
    refresh(&mut h, &[order(1, "LIMIT")]);
    assert!(h.engine.store().order("1").is_some());
    h.errors.clear();

    // Order 1 keeps its stored copy; order 2 has none and drops out.
    refresh(&mut h, &[order(1, "FUTURE_KIND"), order(2, "FUTURE_KIND")]);
    assert!(h.engine.store().order("1").is_some());
    assert!(h.engine.store().order("2").is_none());
    assert_eq!(h.errors, ["Binance open order 2 has an unsupported type"]);
    assert!(
        h.logs
            .contains(&"Binance open order 1 has an unsupported type".to_owned())
    );
    let bad = [order(1, "FUTURE_KIND"), order(2, "FUTURE_KIND")];
    refresh(&mut h, &bad);
    assert_eq!(h.errors.len(), 1, "repeated missing rows stay suppressed");
    // Reused id on another symbol is not the rejected row's retained copy.
    h.engine
        .store_mut()
        .update_order("1", |o| o.symbol = "ETHUSDT".into());
    refresh(&mut h, &bad);
    assert_eq!(h.errors.len(), 2, "a prior Warning must upgrade once");
    assert_eq!(h.errors[1], "Binance open order 1 has an unsupported type");
    refresh(&mut h, &bad);
    assert_eq!(h.errors.len(), 2);
    refresh(&mut h, &[order(1, "LIMIT"), order(2, "LIMIT")]);
    h.engine.store_mut().update_order("2", |o| {
        o.status = safe_cex_engine::model::OrderStatus::Canceled
    });
    refresh(&mut h, &bad);
    assert_eq!(h.errors.len(), 3, "mapping re-arms the missing-copy error");
}

#[test]
fn exhausted_snapshot_authority_keeps_stream_writes_and_never_issues_an_unfenced_read() {
    let mut h = ready();
    safe_cex_engine::test_support::exhaust_order_snapshots(h.engine.store_mut());
    h.message("/private/ws", r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"BTCUSDT","c":"fresh","i":99,"S":"BUY","o":"LIMIT","f":"GTC","q":"1","p":"90","x":"NEW","X":"NEW","l":"0","z":"0","L":"0","t":0}}"#);
    assert!(
        h.engine.store().order("99").is_some(),
        "native writes stay admissible"
    );
    assert!(h.engine.store().loaded().orders);
    for _ in 0..3 {
        h.advance(POLL_MS);
        assert!(!h.has_request("/fapi/v1/openOrders"));
        assert!(!h.has_request("/fapi/v1/openAlgoOrders"));
        assert!(h.engine.store().order("99").is_some());
    }
}

fn listen_key_requests(h: &Harness) -> Vec<&safe_cex_engine::HttpRequest> {
    h.requests
        .iter()
        .filter(|request| request.url.contains("/fapi/v1/listenKey"))
        .collect()
}

/// What was said about the stream, in order.
fn stream_reports(h: &Harness) -> Vec<(Level, String)> {
    h.events
        .iter()
        .filter(|event| event.code == code::STREAM_UNAVAILABLE)
        .map(|event| (event.level, event.message.clone()))
        .collect()
}

/// Lose the open stream; the next listenKey request is out.
fn drop_stream(h: &mut Harness) {
    let socket = h.socket("/private/ws").unwrap();
    h.event(Event::WsClosed { socket, code: 1006 });
    while listen_key_requests(h).is_empty() {
        h.advance(1.0);
    }
}

fn next_listen_key(h: &mut Harness) {
    while listen_key_requests(h).is_empty() {
        h.advance(100.0);
    }
}

const LISTEN_KEY: &str = r#"{"listenKey":"again"}"#;
const INACTIVE: &str = r#"{"code":-2015,"msg":"Invalid API-key, IP, or permissions for action."}"#;

#[test]
fn a_stream_still_down_after_its_retries_is_one_error_that_says_for_how_long() {
    let mut h = ready();
    for outage in 1..=2 {
        drop_stream(&mut h);
        let since = h.now;
        let before = stream_reports(&h).len();
        for tries in 1..=6 {
            next_listen_key(&mut h);
            h.respond("/fapi/v1/listenKey", 503, "unavailable");
            let reports = stream_reports(&h);
            let (level, message) = reports.last().unwrap();
            assert_eq!(reports.len(), before + tries);
            let level_wanted = if tries == 4 {
                Level::Error
            } else {
                Level::Warn
            };
            assert_eq!(
                *level, level_wanted,
                "outage {outage}, try {tries}: {message}"
            );
            let down = (h.now - since) / 1_000.0;
            let lasted = if tries < 4 {
                String::new()
            } else if down < 120.0 {
                format!(" for {} s", down as u64)
            } else {
                format!(" for {} min", (down / 60.0) as u64)
            };
            let start = format!("Binance user data stream unavailable{lasted}: ");
            assert!(message.starts_with(&start), "{start} / {message}");
        }
        // A key alone does not end the outage; the open stream does.
        next_listen_key(&mut h);
        h.respond("/fapi/v1/listenKey", 200, LISTEN_KEY);
        let socket = h.socket("/private/ws").unwrap();
        h.event(Event::WsOpened { socket });
    }
}

#[test]
fn a_stream_back_within_its_retries_is_never_an_error() {
    let mut h = ready();
    drop_stream(&mut h);
    for _ in 0..3 {
        next_listen_key(&mut h);
        h.respond("/fapi/v1/listenKey", 503, "unavailable");
    }
    next_listen_key(&mut h);
    h.respond("/fapi/v1/listenKey", 200, LISTEN_KEY);
    let socket = h.socket("/private/ws").unwrap();
    h.event(Event::WsOpened { socket });
    let reports = stream_reports(&h);
    assert_eq!(reports.len(), 3);
    assert!(reports.iter().all(|(level, _)| *level == Level::Warn));
}

#[test]
fn a_refused_listen_key_is_an_error_at_once_and_only_once() {
    let mut h = ready();
    drop_stream(&mut h);
    for tries in 0..5 {
        next_listen_key(&mut h);
        h.respond("/fapi/v1/listenKey", 400, INACTIVE);
        let level = stream_reports(&h)[tries].0;
        assert_eq!(level == Level::Error, tries == 0, "try {tries}");
    }
}

/// Wait for the keepalive while the account reads keep answering and the stream stays open.
fn next_keepalive(h: &mut Harness) {
    for _ in 0..40 * 60 {
        if !listen_key_requests(h).is_empty() {
            return;
        }
        h.message("/private/ws", r#"{"e":"TRADE_LITE"}"#);
        h.advance(1_000.0);
        while h.has_request("/fapi/v3/account") {
            h.respond("/fapi/v3/account", 200, ACCOUNT);
        }
    }
    panic!("no keepalive within 40 minutes");
}

#[test]
fn a_failed_keepalive_is_a_warning_until_its_retries_fail_too() {
    let mut h = ready();
    for round in 0..2 {
        let before = stream_reports(&h).len();
        for tries in 1..=5 {
            next_keepalive(&mut h);
            assert_eq!(listen_key_requests(&h)[0].method, Method::Put);
            h.respond("/fapi/v1/listenKey", 503, "unavailable");
            let reports = stream_reports(&h);
            assert_eq!(reports.len(), before + tries);
            let (level, message) = reports.last().unwrap();
            assert_eq!(
                *level == Level::Error,
                tries == 4,
                "round {round}: {message}"
            );
            let start = if tries < 4 {
                "Binance user data stream keepalive failed: ".into()
            } else {
                format!(
                    "Binance user data stream keepalive failed for {} min: ",
                    tries - 1
                )
            };
            assert!(message.starts_with(&start), "{message}");
        }
        next_keepalive(&mut h);
        h.respond("/fapi/v1/listenKey", 200, "{}");
    }
}

#[test]
fn a_hung_listen_key_create_is_bounded_and_backs_off() {
    let mut h = ready();
    let socket = h.socket("/private/ws").unwrap();
    h.event(Event::WsClosed { socket, code: 1006 });
    while listen_key_requests(&h).is_empty() {
        h.advance(1.0);
    }
    assert_eq!(listen_key_requests(&h).len(), 1);
    h.advance(19_999.0);
    assert!(stream_reports(&h).is_empty());
    h.advance(1.0);
    assert_eq!(
        stream_reports(&h),
        [(
            Level::Warn,
            "Binance user data stream unavailable: network error: Request timed out (class=orderWrite budget=20000ms elapsed=20000ms)".into()
        )]
    );
    h.take("/fapi/v1/listenKey");
    h.advance(5_000.0);
    assert_eq!(listen_key_requests(&h).len(), 1, "one create after backoff");
}

#[test]
fn listen_key_requests_present_only_the_key_on_livenet_and_sign_on_testnet() {
    for testnet in [false, true] {
        let mut h = Harness::started(Options {
            testnet,
            ..credentials()
        });
        h.respond("/fapi/v1/exchangeInfo", 200, support::EXCHANGE_INFO);
        let create = listen_key_requests(&h)
            .first()
            .copied()
            .cloned()
            .expect("listenKey create after the catalogue");
        assert_eq!(create.method, Method::Post);
        assert!(
            create
                .headers
                .iter()
                .any(|(name, value)| *name == "X-MBX-APIKEY" && value == "api-key")
        );
        assert_eq!(create.url.contains("signature="), testnet, "{}", create.url);
        assert_eq!(create.url.contains("timestamp="), testnet, "{}", create.url);
    }
}

#[test]
fn a_refused_key_ends_the_start_with_the_reason() {
    let refused = r#"{"code":-2015,"msg":"Invalid API-key, IP, or permissions for action"}"#;
    let mut h = Harness::started(credentials());
    h.expect_startup_failure = true;
    h.respond("/fapi/v1/exchangeInfo", 200, support::EXCHANGE_INFO);
    h.respond("/fapi/v1/ticker/24hr", 200, support::DAILY);
    h.respond("/fapi/v1/ticker/bookTicker", 200, support::BOOK_TICKERS);
    h.respond("/fapi/v1/premiumIndex", 200, support::PREMIUM);
    h.respond("/fapi/v1/listenKey", 401, refused);
    h.respond("/fapi/v3/account", 401, refused);
    assert_eq!(h.startup_failures.len(), 1, "{:?}", h.startup_failures);
    let message = &h.startup_failures[0].message;
    assert!(message.contains("Invalid API-key"), "{message}");
}

// Live: a 90 day start with no end answered empty while 7 days answered 16 rows.
#[test]
fn a_fills_start_with_no_end_walks_every_seven_day_window_to_now() {
    let mut h = ready();
    let now = h.engine.signing_clock(h.now).0;
    h.event(Event::Command(Command::Query {
        command: 42,
        query: Query::Fills {
            symbol: Some("BTCUSDT".into()),
            order_id: None,
            from_ms: Some(now - 15.0 * 86_400_000.0),
            to_ms: None,
            limit: None,
        },
    }));
    let mut windows = 0;
    while h.has_request("/fapi/v1/userTrades") {
        let page = h.take("/fapi/v1/userTrades");
        assert!(page.url.contains("endTime="), "{}", page.url);
        windows += 1;
        h.reply(page.id, 200, "", "[]");
    }
    assert_eq!(windows, 3);
}

// Live, 1 attempt in 5: a fill between the REST snapshot and the subscribe stayed lost for 75 s.
#[test]
fn the_first_private_open_reads_orders_and_positions() {
    let h = ready();
    for read in ["ositionRisk", "/openOrders", "/openAlgoOrders"] {
        assert_eq!(h.answered_count(read), 2, "{read}: startup, then the open");
    }
}

#[test]
fn a_refusal_ends_the_start_however_it_arrives() {
    for (status, body) in [
        (
            401,
            r#"{"code":-2015,"msg":"Invalid API-key, IP, or permissions for action"}"#,
        ),
        (
            200,
            r#"{"code":-2015,"msg":"Invalid API-key, IP, or permissions for action"}"#,
        ),
        (401, r#"{"code":-2014,"msg":"API-key format invalid."}"#),
        (
            400,
            r#"{"code":-4109,"msg":"This account is inactive, please activate the account first."}"#,
        ),
    ] {
        let mut h = Harness::started(credentials());
        h.expect_startup_failure = true;
        h.respond("/fapi/v1/exchangeInfo", 200, support::EXCHANGE_INFO);
        h.respond("/fapi/v1/ticker/24hr", 200, support::DAILY);
        h.respond("/fapi/v1/ticker/bookTicker", 200, support::BOOK_TICKERS);
        h.respond("/fapi/v1/premiumIndex", 200, support::PREMIUM);
        h.respond("/fapi/v1/listenKey", status, body);
        h.respond("/fapi/v3/account", status, body);
        assert_eq!(h.startup_failures.len(), 1, "{status} {body}");
    }
}

/// The PEPE take profit: a protective edit whose new trigger already fires, or
/// is nowhere near the market, is refused before its old order is canceled.
fn protective(
    h: &mut Harness,
    kind: OrderType,
    trigger: safe_cex_engine::model::StopTriggerType,
) -> String {
    let id = "8389765519993909000";
    let mut row = h.engine.store().order(id).unwrap().clone();
    row.kind = kind;
    row.side = OrderSide::Sell;
    row.price = if kind == OrderType::TakeProfit {
        99_000.0
    } else {
        91_000.0
    };
    row.amount = 0.0;
    row.filled = 0.0;
    row.reduce_only = true;
    row.close = Some(true);
    row.trigger_type = Some(trigger);
    h.engine.store_mut().upsert_order(row);
    h.engine.store_mut().update_ticker("BTCUSDT", |ticker| {
        ticker.mark = 95_000.0;
        ticker.last = 95_000.0;
    });
    id.into()
}

fn amend(h: &mut Harness, id: &str, price: f64) {
    h.event(Event::Command(Command::AmendOrder {
        command: 12,
        id: id.into(),
        price: Some(price),
        amount: None,
    }));
}

fn failure(h: &Harness) -> &safe_cex_engine::error::VenueError {
    &h.failures
        .iter()
        .find(|(id, _)| *id == 12)
        .expect("a failure")
        .1
}

#[test]
fn a_take_profit_moved_past_the_price_is_refused_before_its_cancel() {
    use safe_cex_engine::model::StopTriggerType::LastPrice;
    let mut h = ready();
    let id = protective(&mut h, OrderType::TakeProfit, LastPrice);
    amend(&mut h, &id, 94_000.0);
    assert!(!h.has_request("/fapi/v1/algoOrder") && !h.has_request("/fapi/v1/order"));
    let error = failure(&h);
    assert_eq!(
        error.outcome,
        Some(safe_cex_engine::error::Outcome::NotSent)
    );
    assert!(error.message.contains("take profit"), "{}", error.message);
}

/// Price 95000. A move, and a placement that replaces the whole-position order already there,
/// follow one rule before the old order is canceled (TEAL-1509).
#[test]
fn a_far_take_profit_is_moved_and_placed_and_a_far_stop_is_not() {
    use OrderSide::{Buy, Sell};
    use OrderType::{StopLoss, TakeProfit};
    use safe_cex_engine::model::StopTriggerType::LastPrice;
    for (position, kind, side, trigger, refused) in [
        ("long", TakeProfit, Sell, 1_000_000.0, false),
        ("long", TakeProfit, Sell, 5_000.0, true),
        ("long", StopLoss, Sell, 5_000.0, true),
        ("long", StopLoss, Sell, 40_000.0, false),
        ("short", TakeProfit, Buy, 5_000.0, false),
        ("short", TakeProfit, Buy, 1_000_000.0, true),
        ("short", StopLoss, Buy, 1_000_000.0, true),
        ("short", StopLoss, Buy, 200_000.0, false),
    ] {
        for places in [false, true] {
            let case = format!("{position} {kind:?} at {trigger}, places {places}");
            let mut h = ready();
            let id = protective(&mut h, kind, LastPrice);
            if side == Buy {
                h.engine
                    .store_mut()
                    .update_positions(|position| position.side = PositionSide::Short);
            }
            h.engine.store_mut().update_order(&id, |order| {
                order.side = side;
                if side == Buy {
                    order.price = if kind == TakeProfit {
                        91_000.0
                    } else {
                        99_000.0
                    };
                }
            });
            if places {
                let order = serde_json::from_value(serde_json::json!({
                    "symbol": "BTCUSDT", "type": kind, "side": side, "price": trigger,
                    "amount": 0, "reduceOnly": true, "close": true,
                }))
                .unwrap();
                place(&mut h, 12, vec![order]);
            } else {
                amend(&mut h, &id, trigger);
            }
            if refused {
                assert!(!h.has_request("/fapi/v1/algoOrder"), "{case}");
                let error = failure(&h);
                assert_eq!(
                    error.outcome,
                    Some(safe_cex_engine::error::Outcome::NotSent),
                    "{case}"
                );
                assert!(
                    error
                        .message
                        .contains("x away from the BTCUSDT price 95000;"),
                    "{case}: {}",
                    error.message
                );
            } else {
                let refusals: Vec<_> = h.failures.iter().map(|(_, e)| &e.message).collect();
                assert!(refusals.is_empty(), "{case}: {refusals:?}");
                let first = h.take("/fapi/v1/algoOrder");
                assert_eq!(first.method, Method::Delete, "{case}");
            }
        }
    }
}

/// On a stale ticker nothing is refused up front; a refused replacement puts the old order back.
fn refused_after_cancel(restore: Option<&str>) -> Harness {
    use safe_cex_engine::model::StopTriggerType::LastPrice;
    let mut h = ready();
    let id = protective(&mut h, OrderType::TakeProfit, LastPrice);
    advance_with_account_replies(&mut h, 10_000.0);
    amend(&mut h, &id, 94_000.0);
    let cancel = h.take("/fapi/v1/algoOrder");
    assert_eq!(cancel.method, Method::Delete);
    h.reply(
        cancel.id,
        200,
        "",
        r#"{"algoId":8389765519993909000,"code":"200","msg":"success"}"#,
    );
    let replacement = h.take("/fapi/v1/algoOrder");
    assert_eq!(
        param(&replacement.url, "triggerPrice").as_deref(),
        Some("94000")
    );
    h.reply(
        replacement.id,
        400,
        "",
        r#"{"code":-2021,"msg":"Order would immediately trigger."}"#,
    );
    let restored = h.take("/fapi/v1/algoOrder");
    assert_eq!(restored.method, Method::Post);
    for (name, value) in [
        ("triggerPrice", "99000"),
        ("type", "TAKE_PROFIT_MARKET"),
        ("side", "SELL"),
        ("workingType", "CONTRACT_PRICE"),
        ("closePosition", "true"),
    ] {
        assert_eq!(param(&restored.url, name).as_deref(), Some(value), "{name}");
    }
    match restore {
        None => h.reply(
            restored.id,
            200,
            "",
            r#"{"algoId":2146799,"algoStatus":"NEW"}"#,
        ),
        Some(body) => h.reply(restored.id, 400, "", body),
    }
    h
}

#[test]
fn a_refused_take_profit_replacement_puts_the_old_one_back() {
    let h = refused_after_cancel(None);
    let error = failure(&h);
    assert_eq!(
        error.protection,
        Some(safe_cex_engine::error::Protection::Restored),
        "{error:?} {:?}",
        h.failures
    );
    assert!(error.message.contains("put back"), "{}", error.message);
    assert!(
        error.message.contains("Order would immediately trigger"),
        "{}",
        error.message
    );
    assert!(!h.has_request("/fapi/v1/algoOrder"), "never loops");
}

#[test]
fn a_take_profit_that_cannot_be_put_back_says_the_position_is_unprotected() {
    let h = refused_after_cancel(Some(
        r#"{"code":-2021,"msg":"Order would immediately trigger."}"#,
    ));
    let error = failure(&h);
    assert_eq!(
        error.protection,
        Some(safe_cex_engine::error::Protection::Unprotected)
    );
    assert!(
        error.message.contains("has no take profit"),
        "{}",
        error.message
    );
    assert!(!h.has_request("/fapi/v1/algoOrder"), "never loops");
}

/// codex-mxb4mq's P1: a replacement whose outcome is unknown (-1007) may have
/// landed, so putting the old take profit back could leave two. It is never restored.
#[test]
fn an_unknown_replacement_outcome_never_puts_the_old_take_profit_back() {
    use safe_cex_engine::model::StopTriggerType::LastPrice;
    let mut h = ready();
    let id = protective(&mut h, OrderType::TakeProfit, LastPrice);
    advance_with_account_replies(&mut h, 10_000.0);
    amend(&mut h, &id, 94_000.0);
    let cancel = h.take("/fapi/v1/algoOrder");
    h.reply(
        cancel.id,
        200,
        "",
        r#"{"algoId":8389765519993909000,"code":"200","msg":"success"}"#,
    );
    let replacement = h.take("/fapi/v1/algoOrder");
    h.reply(
        replacement.id,
        400,
        "",
        r#"{"code":-1007,"msg":"Timeout waiting for response from backend server. Send status unknown; execution status unknown."}"#,
    );
    assert!(
        !h.has_request("/fapi/v1/algoOrder"),
        "no restore after an unknown outcome"
    );
    let error = failure(&h);
    assert_eq!(
        error.outcome,
        Some(safe_cex_engine::error::Outcome::Unknown)
    );
    assert_eq!(error.protection, None);
    assert!(
        error
            .message
            .contains("take profit was cancelled, but its replacement wasn’t confirmed"),
        "{}",
        error.message
    );
}

// codex-mxb4mq's #3018 reproducers, kept as regression tests.

fn review_3018_pending_replacement() -> (Harness, safe_cex_engine::HttpRequest) {
    use safe_cex_engine::model::StopTriggerType::LastPrice;
    let mut h = ready();
    let id = protective(&mut h, OrderType::TakeProfit, LastPrice);
    advance_with_account_replies(&mut h, 10_000.0);
    amend(&mut h, &id, 94_000.0);
    let cancel = h.take("/fapi/v1/algoOrder");
    assert_eq!(cancel.method, Method::Delete);
    h.reply(
        cancel.id,
        200,
        "",
        r#"{"algoId":8389765519993909000,"code":"200","msg":"success"}"#,
    );
    let replacement = h.take("/fapi/v1/algoOrder");
    assert_eq!(
        param(&replacement.url, "triggerPrice").as_deref(),
        Some("94000")
    );
    (h, replacement)
}
/// A signature refusal (-1022) is proven: after the landed cancel it is not resent
/// (its known effects suppress the resend), and the old take profit goes back once.
#[test]
fn review_3018_signature_refusal_puts_the_old_take_profit_back_once() {
    let (mut h, replacement) = review_3018_pending_replacement();
    h.reply(
        replacement.id,
        400,
        "",
        r#"{"code":-1022,"msg":"Signature for this request is not valid."}"#,
    );
    let restore = h.take("/fapi/v1/algoOrder");
    assert_eq!(
        param(&restore.url, "triggerPrice").as_deref(),
        Some("99000")
    );
    h.reply(
        restore.id,
        200,
        "",
        r#"{"algoId":2146799,"algoStatus":"NEW"}"#,
    );
    assert!(
        !h.has_request("/fapi/v1/algoOrder"),
        "one put-back, no second protective order"
    );
    assert_eq!(
        failure(&h).protection,
        Some(safe_cex_engine::error::Protection::Restored)
    );
}
#[test]
fn review_3018_unknown_replacement_must_not_restore() {
    let (mut h, replacement) = review_3018_pending_replacement();
    h.reply(replacement.id,400,"",r#"{"code":-1007,"msg":"Timeout waiting for response from backend server. Send status unknown; execution status unknown."}"#);
    assert!(
        !h.has_request("/fapi/v1/algoOrder"),
        "unknown replacement must not add old protection"
    );
}
#[test]
fn review_3018_refused_restore_working_control() {
    let h = refused_after_cancel(None);
    assert_eq!(
        failure(&h).protection,
        Some(safe_cex_engine::error::Protection::Restored)
    );
    assert!(!h.has_request("/fapi/v1/algoOrder"));
}

#[test]
fn review_3018_book_update_must_not_freshen_a_stale_mark_stream() {
    use safe_cex_engine::model::StopTriggerType::MarkPrice;
    let mut h = ready();
    let id = protective(&mut h, OrderType::StopLoss, MarkPrice);
    let at = h
        .engine
        .store()
        .reference_seen_at("BTCUSDT", MarkPrice)
        .unwrap();
    h.now += 10_000.;
    h.message(
        "/public/ws",
        r#"{"e":"bookTicker","s":"BTCUSDT","b":"95001","a":"95002"}"#,
    );
    assert!(h.now - at > 5_000.);
    assert_eq!(
        h.engine.store().ticker("BTCUSDT").unwrap().bid,
        95001.,
        "real book delta applied"
    );
    assert_eq!(h.engine.store().ticker("BTCUSDT").unwrap().mark, 95000.);
    amend(&mut h, &id, 96000.);
    assert!(
        h.has_request("/fapi/v1/algoOrder"),
        "a fresh bid must not refuse a trigger against stale MarkPrice; terminal {:?}",
        h.result(12)
    );
}
#[test]
fn review_3018_stale_mark_stream_working_control() {
    use safe_cex_engine::model::StopTriggerType::MarkPrice;
    let mut h = ready();
    let id = protective(&mut h, OrderType::StopLoss, MarkPrice);
    h.now += 10_000.;
    amend(&mut h, &id, 96000.);
    let cancel = h.take("/fapi/v1/algoOrder");
    assert_eq!(cancel.method, Method::Delete);
}

/// A put-back whose own outcome is unknown may have landed: neither restored nor unprotected.
#[test]
fn a_put_back_of_unknown_outcome_claims_no_protection() {
    let h = refused_after_cancel(Some(
        r#"{"code":-1007,"msg":"Timeout waiting for response from backend server. Send status unknown; execution status unknown."}"#,
    ));
    let error = failure(&h);
    assert_eq!(error.protection, None, "{error:?}");
    assert!(error.message.contains("confirm"), "{}", error.message);
    assert!(!h.has_request("/fapi/v1/algoOrder"), "never loops");
}

/// A stale snapshot that misses both resting rows drops them.
fn lose_usd_m_rows(h: &mut Harness) {
    h.order_read_due();
    h.respond("/fapi/v1/openOrders", 200, "[]");
    h.respond("/fapi/v1/openAlgoOrders", 200, "[]");
    assert!(h.engine.store().lost_order("8389765519993909000").is_some());
    assert!(h.engine.store().lost_order("2146760").is_some());
}

#[test]
fn review_a_a_lost_order_filled_on_the_stream_is_forgotten_and_refused_unsent() {
    let mut h = ready();
    lose_usd_m_rows(&mut h);
    h.message("/private/ws", r#"{"e":"ORDER_TRADE_UPDATE","E":1568879465651,"T":1568879465650,"o":{"s":"BTCUSDT","c":"abc","S":"BUY","o":"LIMIT","f":"GTC","q":"0.004","p":"90000","ap":"90000","sp":"0","x":"TRADE","X":"FILLED","i":8389765519993909000,"l":"0.003","z":"0.004","L":"90000","T":1568879465650,"t":1,"b":"0","a":"0","m":false,"R":false,"wt":"CONTRACT_PRICE","ot":"LIMIT","ps":"BOTH","cp":false,"rp":"0"}}"#);
    assert!(
        h.engine.store().lost_order("8389765519993909000").is_none(),
        "{:?}",
        h.engine.store().lost_order("8389765519993909000")
    );
    h.event(Event::Command(Command::CancelOrders {
        command: 73,
        ids: vec!["8389765519993909000".into()],
    }));
    assert!(!h.has_request("/fapi/v1/order?"), "{:?}", h.paths());
    assert!(h.result(73).unwrap().is_err(), "{:?}", h.result(73));
}

#[test]
fn review_a_a_lost_algo_order_triggered_on_the_stream_is_forgotten() {
    let mut h = ready();
    lose_usd_m_rows(&mut h);
    h.message("/private/ws", r#"{"e":"ALGO_UPDATE","o":{"aid":2146760,"caid":"x","at":"CONDITIONAL","o":"STOP_MARKET","s":"BTCUSDT","S":"SELL","ps":"BOTH","f":"GTC","q":"0","X":"TRIGGERED","tp":"85000","p":"0","wt":"MARK_PRICE","R":false,"cp":true}}"#);
    assert!(
        h.engine.store().lost_order("2146760").is_none(),
        "{:?}",
        h.engine.store().lost_order("2146760")
    );
}

#[test]
fn usd_m_lost_limit_and_stop_rows_still_cancel_by_their_own_ids() {
    let mut h = ready();
    lose_usd_m_rows(&mut h);
    h.event(Event::Command(Command::CancelOrders {
        command: 71,
        ids: vec!["8389765519993909000".into()],
    }));
    let cancel = h.take("/fapi/v1/order?");
    assert_eq!(cancel.method, Method::Delete);
    assert!(cancel.url.contains("symbol=BTCUSDT"), "{}", cancel.url);
    assert!(
        cancel.url.contains("orderId=8389765519993909000"),
        "{}",
        cancel.url
    );
    h.event(Event::Command(Command::CancelOrders {
        command: 72,
        ids: vec!["2146760".into()],
    }));
    let cancel = h.take("/fapi/v1/algoOrder");
    assert_eq!(cancel.method, Method::Delete);
    assert!(cancel.url.contains("algoId=2146760"), "{}", cancel.url);
}

#[test]
fn review_b_a_lost_row_the_stream_reports_filled_is_not_cancelled_as_success() {
    let mut h = ready();
    h.order_read_due();
    h.respond("/fapi/v1/openOrders", 200, "[]");
    h.respond("/fapi/v1/openAlgoOrders", 200, "[]");
    assert!(h.engine.store().order("8389765519993909000").is_none());
    // The stream reports the dropped order filled while the store lists no row of it.
    h.message("/private/ws", r#"{"e":"ORDER_TRADE_UPDATE","E":1579276756100,"T":1579276756100,"o":{"s":"BTCUSDT","c":"abc","S":"BUY","o":"LIMIT","f":"GTC","q":"0.004","p":"90000","ap":"90000","sp":"0","x":"TRADE","X":"FILLED","i":8389765519993909000,"l":"0.003","z":"0.004","L":"90000","T":1579276756100,"t":7,"b":"0","a":"0","m":true,"R":false,"wt":"CONTRACT_PRICE","ot":"LIMIT","ps":"BOTH","cp":false,"rp":"0"}}"#);
    h.event(Event::Command(Command::CancelOrders {
        command: 73,
        ids: vec!["8389765519993909000".into()],
    }));
    if h.has_request("/fapi/v1/order?") {
        let cancel = h.take("/fapi/v1/order?");
        h.reply(
            cancel.id,
            400,
            "",
            r#"{"code":-2011,"msg":"Unknown order sent."}"#,
        );
        panic!(
            "a filled order's cancel reached the wire; -2011 reported {:?}",
            h.result(73)
        );
    }
}

#[test]
fn review_b_a_lost_algo_the_stream_reports_triggered_is_not_cancelled() {
    let mut h = ready();
    h.order_read_due();
    h.respond("/fapi/v1/openOrders", 200, "[]");
    h.respond("/fapi/v1/openAlgoOrders", 200, "[]");
    assert!(h.engine.store().order("2146760").is_none());
    h.message("/private/ws", r#"{"e":"ALGO_UPDATE","T":1750515742297,"E":1750515742303,"o":{"caid":"x","aid":2146760,"at":"CONDITIONAL","o":"STOP_MARKET","s":"BTCUSDT","S":"SELL","ps":"BOTH","f":"GTC","q":"0","X":"TRIGGERED","ai":"99","ap":"0","aq":"0","act":"0","tp":"85000","p":"0","V":"EXPIRE_MAKER","wt":"MARK_PRICE","pm":"NONE","cp":true,"pP":false,"R":false,"tt":0,"it":0,"rm":""}}"#);
    h.event(Event::Command(Command::CancelOrders {
        command: 74,
        ids: vec!["2146760".into()],
    }));
    assert!(
        !h.has_request("/fapi/v1/algoOrder"),
        "a triggered algo's stale copy reached the wire"
    );
}

#[test]
fn review_a_a_lost_order_partly_filled_on_the_stream_stays_cancellable() {
    let mut h = ready();
    lose_usd_m_rows(&mut h);
    h.message("/private/ws", r#"{"e":"ORDER_TRADE_UPDATE","E":1568879465651,"T":1568879465650,"o":{"s":"BTCUSDT","c":"abc","S":"BUY","o":"LIMIT","f":"GTC","q":"0.004","p":"90000","ap":"90000","sp":"0","x":"TRADE","X":"PARTIALLY_FILLED","i":8389765519993909000,"l":"0.001","z":"0.002","L":"90000","T":1568879465650,"t":2,"b":"0","a":"0","m":false,"R":false,"wt":"CONTRACT_PRICE","ot":"LIMIT","ps":"BOTH","cp":false,"rp":"0"}}"#);
    let kept = h.engine.store().lost_order("8389765519993909000").cloned();
    let kept = kept.expect("the open remainder stays cancellable");
    assert_eq!(kept.filled, 0.002, "{kept:?}");
    h.event(Event::Command(Command::CancelOrders {
        command: 75,
        ids: vec!["8389765519993909000".into()],
    }));
    let cancel = h.take("/fapi/v1/order?");
    assert!(
        cancel.url.contains("orderId=8389765519993909000"),
        "{}",
        cancel.url
    );
}

#[test]
fn review_b_d_a_partly_filled_lost_rows_cancel_answered_unknown_order_forgets_its_copy() {
    let mut h = ready();
    lose_usd_m_rows(&mut h);
    h.message("/private/ws", r#"{"e":"ORDER_TRADE_UPDATE","E":1568879465651,"T":1568879465650,"o":{"s":"BTCUSDT","c":"abc","S":"BUY","o":"LIMIT","f":"GTC","q":"0.004","p":"90000","ap":"90000","sp":"0","x":"TRADE","X":"PARTIALLY_FILLED","i":8389765519993909000,"l":"0.001","z":"0.002","L":"90000","T":1568879465650,"t":2,"b":"0","a":"0","m":false,"R":false,"wt":"CONTRACT_PRICE","ot":"LIMIT","ps":"BOTH","cp":false,"rp":"0"}}"#);
    // The final fill's frame is missed; the cancel finds the order gone.
    h.event(Event::Command(Command::CancelOrders {
        command: 76,
        ids: vec!["8389765519993909000".into()],
    }));
    let cancel = h.take("/fapi/v1/order?");
    h.reply(
        cancel.id,
        400,
        "",
        r#"{"code":-2011,"msg":"Unknown order sent."}"#,
    );
    h.answer_gone(
        "/fapi/v1/order?",
        "orderId=8389765519993909000",
        "BTCUSDT",
        ("8389765519993909000", "abc"),
        "CANCELED",
    );
    assert!(
        h.result(76).is_some_and(|result| result.is_ok()),
        "-2011 and a cancelled status are a cancel success"
    );
    let kept = h.engine.store().lost_order("8389765519993909000").cloned();
    assert!(
        kept.is_none(),
        "-2011 answered, yet the copy stays cancellable: {kept:?}"
    );
}

/// A released -1022 grants one resend; when its signature is then refused, the
/// engine journal alone seals the placement Unknown and reports it exactly once.
#[test]
fn a_refused_resend_signature_after_a_signature_rejection_reports_unknown_once() {
    let (venue, inner) = credentials().build();
    let refuse = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut engine = safe_cex_engine::test_support::seeded_engine(venue);
    engine
        .set_signer(Some(std::sync::Arc::new(
            safe_cex_engine::test_support::RefusingSigner {
                inner,
                refuse: refuse.clone(),
            },
        )))
        .unwrap();
    engine
        .set_public_feed_policy(safe_cex_engine::PublicFeedPolicy::Direct)
        .unwrap();
    let mut h = Harness::from_engine(engine);
    h.respond("/fapi/v1/exchangeInfo", 200, support::EXCHANGE_INFO);
    h.respond("/fapi/v1/leverageBracket", 200, r#"[{"symbol":"BTCUSDT","brackets":[{"bracket":1,"initialLeverage":125,"notionalCap":50000}]}]"#);
    let mut h = ready_from(h);
    place(&mut h, 92, vec![limit(OrderSide::Buy, 1., 100.)]);
    let write = h.take("/fapi/v1/order");
    let before = h.events.len();
    refuse.store(true, std::sync::atomic::Ordering::SeqCst);
    h.reply(
        write.id,
        400,
        "",
        r#"{"code":-1022,"msg":"Signature for this request is not valid."}"#,
    );
    assert!(
        !h.has_request("/fapi/v1/order"),
        "the resend was refused unsigned"
    );
    let error = &h
        .failures
        .iter()
        .find(|(command, _)| *command == 92)
        .expect("one terminal")
        .1;
    assert_eq!(
        error.outcome,
        Some(safe_cex_engine::Outcome::Unknown),
        "{error:?}"
    );
    let events: Vec<_> = h.events[before..]
        .iter()
        .filter(|event| event.code == "order.outcome_unknown")
        .collect();
    assert_eq!(events.len(), 1, "{events:?}");
    let fields = &events[0].fields;
    assert!(
        fields.contains(&("request", write.id.0.to_string().into())),
        "{fields:?}"
    );
    assert!(fields.contains(&("status", 400u16.into())), "{fields:?}");
    h.advance(1_000.);
    let later = h.events[before..]
        .iter()
        .filter(|event| event.code == "order.outcome_unknown")
        .count();
    assert_eq!(later, 1, "reported exactly once");
}

#[test]
fn malformed_position_notification_fences_an_older_empty_census() {
    let mut h = ready();
    let update = r#"{"e":"ACCOUNT_UPDATE","a":{"P":[{"s":"BTCUSDT","pa":"0.015","ep":"95500","up":"20","mt":"cross","ps":"BOTH"}]}}"#;
    h.message("/private/ws", update);
    let risk = h.take("/fapi/v3/positionRisk");
    let config = h.take("/fapi/v1/symbolConfig");
    h.message("/private/ws", r#"{"e":"ACCOUNT_UPDATE","a":{"P":"bad"}}"#);
    assert!(!h.engine.store().positions_complete());
    h.reply(risk.id, 200, "", "[]");
    h.reply(config.id, 200, "", SYMBOL_CONFIG);
    assert!(!h.engine.store().positions_complete());
}

// TEAL-1194: a triggered limit went to /fapi/v1/order as a plain limit.
#[test]
fn an_entry_with_a_trigger_goes_to_the_algo_endpoint() {
    let mut h = ready();
    let mark = h.engine.store().ticker("BTCUSDT").unwrap().mark;
    for (command, kind, native) in [
        (7, OrderType::Limit, "STOP"),
        (8, OrderType::Market, "STOP_MARKET"),
    ] {
        let mut opts = conditional(mark * 1.1, Some(mark * 0.9));
        opts.kind = kind;
        opts.reduce_only = Some(true);
        place(&mut h, command, vec![opts]);
        assert!(!h.has_request("/fapi/v1/order?"));
        let sent = h.take("/fapi/v1/algoOrder");
        let q = query_of(&sent.url);
        let get = |name: &str| q.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
        assert_eq!(get("type"), Some(native));
        assert!(get("triggerPrice").is_some());
        assert_eq!(get("price").is_some(), kind == OrderType::Limit);
        assert_eq!(get("reduceOnly"), Some("true"));
        h.reply(sent.id, 200, "", r#"{"algoId":1,"clientAlgoId":"x"}"#);
    }
}
