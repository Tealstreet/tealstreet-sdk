#![allow(dead_code)]
mod support;

use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, model::PlaceOrderOpts};
use safe_cex_venue_okx::Okx;
use serde_json::{Value, json};
use support::*;

const MARKET: &str = r#"{"instId":"BTC-USDT","instType":"SPOT","baseCcy":"BTC","quoteCcy":"USDT","state":"live","lotSz":"0.00001","tickSz":"0.1","minSz":"0.0001","maxLmtSz":"100","maxMktSz":"1000000"}"#;
const TICKER: &str = r#"{"instId":"BTC-USDT","last":"40000","open24h":"38000","bidPx":"39999.9","askPx":"40000.1","vol24h":"1.25","volCcy24h":"50000"}"#;
const BALANCE: &str = r#"{"totalEq":"9999","details":[{"ccy":"USDT","cashBal":"100","availBal":"90","eq":"100","eqUsd":"100"},{"ccy":"BTC","cashBal":"0.002","availBal":"0.002","eq":"0.002","eqUsd":"80"}]}"#;

fn request(action: &Action) -> &HttpRequest {
    let Action::Http(request) = action else {
        panic!("expected HTTP action");
    };
    request
}

fn signed_headers(action: &Action, demo: bool) {
    let headers = &request(action).headers;
    assert!(
        request(action)
            .signer_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("ok-access-sign"))
            || headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("ok-access-sign"))
    );
    assert_eq!(
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-simulated-trading"))
            .map(|(_, v)| v.as_str()),
        demo.then_some("1")
    );
}

fn account(demo: bool) -> Engine<Okx> {
    account_with_orders(demo, "")
}

fn account_with_orders(demo: bool, orders: &str) -> Engine<Okx> {
    let mut engine = engine_with_constructor(
        FixtureOptions {
            testnet: demo,
            eea: true,
            key: Some("test-key".into()),
            secret: Some("test-secret".into()),
            passphrase: Some("test-passphrase".into()),
            broker_id: Some("testbroker".into()),
            ..FixtureOptions::default()
        },
        Okx::new_spot,
    )
    .unwrap();
    engine.start(0.0);
    let catalogue = take_http(&mut prepared(&mut engine, 0.0));
    assert!(
        request(&catalogue)
            .url
            .ends_with("instruments?instType=SPOT")
    );
    assert!(request(&catalogue).url.starts_with(if demo {
        "https://openapi.okx.com/"
    } else {
        "https://www.okx.com/"
    }));
    let preopen = r#"{"instId":"XTEST-USDT","instType":"SPOT","state":"preopen"}"#;
    reply(
        &mut engine,
        &catalogue,
        &envelope(&format!("{MARKET},{preopen}")),
        1.0,
    );
    assert!(engine.store().market_by_id("XTEST-USDT").is_none());

    let mut pending = prepared(&mut engine, 1.0);
    let mut responses = Vec::new();
    while let Some(action) = pending.pop() {
        let Action::Http(http) = &action else {
            continue;
        };
        let path = http.url.split_once("/api/v5/").unwrap().1;
        let row = match path {
            "market/tickers?instType=SPOT" => TICKER,
            "account/config" => {
                signed_headers(&action, demo);
                r#"{"posMode":"long_short_mode","acctLv":"2"}"#
            }
            "account/balance" => {
                signed_headers(&action, demo);
                BALANCE
            }
            "trade/orders-pending?instType=SPOT" => orders,
            path if path.starts_with("trade/orders-algo-pending?instType=SPOT&ordType=") => "",
            _ => panic!("unexpected spot startup request {path}"),
        };
        responses.push(path.to_owned());
        reply(&mut engine, &action, &envelope(row), 2.0);
        pending.extend(prepared(&mut engine, 2.0));
    }
    assert!(responses.iter().any(|path| path == "account/balance"));
    assert!(engine.store().loaded().orders);
    assert!(engine.store().loaded().balance);
    assert!(engine.store().loaded().positions);
    assert!(engine.store().positions().is_empty());
    assert!(!engine.store().hedged());
    assert_eq!(
        engine.store().market("BTCUSDT").unwrap().is_spot,
        Some(true)
    );
    let ticker = engine.store().ticker("BTCUSDT").unwrap();
    assert_eq!((ticker.volume, ticker.quote_volume), (1.25, 50_000.0));
    assert_eq!(engine.store().balance().total, 180.0);
    assert_eq!(engine.store().balance().free, 170.0);
    engine
}

fn place(engine: &mut Engine<Okx>, command: u32, order: Value) -> Action {
    let order: PlaceOrderOpts = serde_json::from_value(order).unwrap();
    engine.handle(
        3.0,
        Event::Command(Command::PlaceOrders {
            command,
            orders: vec![order],
        }),
    );
    take_http(&mut prepared(engine, 3.0))
}

fn body(action: &Action) -> Value {
    serde_json::from_str(request(action).body.as_deref().unwrap()).unwrap()
}

#[test]
fn both_modes_place_cash_orders_with_base_sizing_and_the_broker_tag() {
    for demo in [false, true] {
        let limit = place(
            &mut account(demo),
            1,
            json!({
                "type":"limit","side":"buy","symbol":"BTCUSDT","amount":0.001,
                "price":39000,"timeInForce":"PostOnly","clientOrderId":"spotLimit"
            }),
        );
        signed_headers(&limit, demo);
        assert_eq!(
            body(&limit),
            json!([{
                "instId":"BTC-USDT","tdMode":"cash","tag":"testbroker","side":"buy",
                "ordType":"post_only","clOrdId":"spotLimit","sz":"0.001","px":"39000"
            }])
        );
        let market = place(
            &mut account(demo),
            1,
            json!({
                "type":"market","side":"buy","symbol":"BTCUSDT","amount":0.001,"clientOrderId":"spotMarket"
            }),
        );
        signed_headers(&market, demo);
        assert_eq!(
            body(&market),
            json!([{
                "instId":"BTC-USDT","tdMode":"cash","tag":"testbroker","side":"buy",
                "ordType":"market","clOrdId":"spotMarket","sz":"0.001","tgtCcy":"base_ccy","banAmend":true
            }])
        );
    }
}

#[test]
fn standalone_conditional_and_oco_use_the_same_cash_configuration() {
    let conditional = place(
        &mut account(false),
        1,
        json!({
            "type":"stop_market","side":"buy","symbol":"BTCUSDT","amount":0.001,
            "price":41000,"clientOrderId":"spotStop"
        }),
    );
    assert!(request(&conditional).url.ends_with("/trade/order-algo"));
    assert_eq!(
        body(&conditional),
        json!({
            "instId":"BTC-USDT","tdMode":"cash","tag":"testbroker","side":"buy","ordType":"conditional",
            "algoClOrdId":"spotStop","sz":"0.001","tgtCcy":"base_ccy","slTriggerPx":"41000",
            "slOrdPx":"-1","slTriggerPxType":"last"
        })
    );
    let oco = place(
        &mut account(true),
        1,
        json!({
            "type":"conditional","side":"sell","symbol":"BTCUSDT","amount":0.001,
            "stopLoss":35000,"takeProfit":45000,"clientOrderId":"spotOco"
        }),
    );
    signed_headers(&oco, true);
    assert_eq!(
        body(&oco),
        json!({
            "instId":"BTC-USDT","tdMode":"cash","tag":"testbroker","side":"sell","ordType":"oco","algoClOrdId":"spotOco","sz":"0.001",
            "slTriggerPx":"35000","slOrdPx":"-1","slTriggerPxType":"last",
            "tpTriggerPx":"45000","tpOrdPx":"-1","tpTriggerPxType":"last"
        })
    );
}

#[test]
fn reduce_only_orders_are_plain_cash_orders() {
    // The web TP/SL ticket always sends reduceOnly with triggerPrice equal to price.
    let stop = place(
        &mut account(false),
        1,
        json!({
            "type":"stop_market","side":"sell","symbol":"BTCUSDT","amount":0.001,"price":35000,
            "triggerPrice":35000,"reduceOnly":true,"clientOrderId":"spotStop"
        }),
    );
    assert_eq!(
        body(&stop),
        json!({
            "instId":"BTC-USDT","tdMode":"cash","tag":"testbroker","side":"sell","ordType":"conditional",
            "algoClOrdId":"spotStop","sz":"0.001","slTriggerPx":"35000","slOrdPx":"-1","slTriggerPxType":"last"
        })
    );
    let market = place(
        &mut account(false),
        1,
        json!({
            "type":"market","side":"sell","symbol":"BTCUSDT","amount":0.001,"reduceOnly":true,
            "close":true,"clientOrderId":"spotMarket"
        }),
    );
    assert_eq!(
        body(&market),
        json!([{
            "instId":"BTC-USDT","tdMode":"cash","tag":"testbroker","side":"sell",
            "ordType":"market","clOrdId":"spotMarket","sz":"0.001","tgtCcy":"base_ccy","banAmend":true
        }])
    );
}

#[test]
fn spot_amend_and_cancel_use_the_selected_instrument_and_native_order_id() {
    let orders = r#"{"instId":"BTC-USDT","instType":"SPOT","tdMode":"cash","ordId":"101","side":"buy","ordType":"limit","sz":"0.001","px":"39000","accFillSz":"0","state":"live"},
        {"instId":"BTC-USDT","instType":"SPOT","tdMode":"cross","ordId":"102","side":"buy","ordType":"limit","sz":"0.001","px":"39000","accFillSz":"0","state":"live"}"#;
    let mut engine = account_with_orders(false, orders);
    assert!(engine.store().order("101").is_some());
    assert!(engine.store().order("102").is_none());
    engine.handle(
        3.0,
        Event::Command(Command::AmendOrder {
            command: 1,
            id: "101".into(),
            price: Some(38800.04),
            amount: Some(0.002),
        }),
    );
    let amend = take_http(&mut prepared(&mut engine, 3.0));
    assert!(request(&amend).url.ends_with("/trade/amend-order"));
    assert_eq!(
        body(&amend),
        json!({"instId":"BTC-USDT","ordId":"101","newPx":"38800","newSz":"0.002"})
    );
    reply(
        &mut engine,
        &amend,
        &envelope(r#"{"ordId":"101","sCode":"0","sMsg":""}"#),
        4.0,
    );
    prepared(&mut engine, 4.0);
    engine.handle(
        5.0,
        Event::Command(Command::CancelOrders {
            command: 2,
            ids: vec!["101".into()],
        }),
    );
    let cancel = take_http(&mut prepared(&mut engine, 5.0));
    assert!(request(&cancel).url.ends_with("/trade/cancel-batch-orders"));
    assert_eq!(body(&cancel), json!([{"instId":"BTC-USDT","ordId":"101"}]));
}

#[test]
fn the_history_axes_request_spot() {
    use safe_cex_engine::Query;
    for (query, endpoint) in [
        (
            Query::Fills {
                symbol: Some("BTCUSDT".into()),
                order_id: None,
                from_ms: None,
                to_ms: None,
                limit: Some(10),
            },
            "/trade/fills?instType=SPOT&instId=BTC-USDT",
        ),
        (
            Query::OrderHistory {
                symbol: None,
                from_ms: None,
                to_ms: None,
                limit: Some(10),
            },
            "/trade/orders-history?instType=SPOT",
        ),
    ] {
        let mut engine = account(true);
        engine.handle(3.0, Event::Command(Command::Query { command: 1, query }));
        let read = take_http(&mut prepared(&mut engine, 3.0));
        signed_headers(&read, true);
        assert!(
            request(&read).url.contains(endpoint),
            "{}",
            request(&read).url
        );
    }
}

#[test]
fn account_wide_fills_reach_the_venue_and_keep_every_cash_market() {
    use safe_cex_engine::Query;
    let mut engine = account(false);
    let query = Query::Fills {
        symbol: None,
        order_id: None,
        from_ms: None,
        to_ms: None,
        limit: Some(1),
    };
    engine.handle(3.0, Event::Command(Command::Query { command: 1, query }));
    let read = take_http(&mut prepared(&mut engine, 3.0));
    let url = &request(&read).url;
    assert!(url.contains("/trade/fills?instType=SPOT&limit="), "{url}");
    let row = r#"{"instId":"BTC-USDT","instType":"SPOT","tradeId":"7","billId":"8","ordId":"9","side":"buy","fillPx":"40000","fillSz":"0.001","fee":"-0.000001","feeCcy":"BTC","ts":"1700000000000","fillTime":"1700000000000"}"#;
    reply(&mut engine, &read, &envelope(row), 4.0);
    let body = actions(&mut engine)
        .into_iter()
        .find_map(|action| match action {
            Action::Notice(safe_cex_engine::Notice::CommandDone { result, .. }) => Some(result),
            _ => None,
        })
        .expect("the read completes");
    let fills: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(fills[0]["symbol"], "BTCUSDT");
    assert_eq!(fills[0]["qty"], 0.001);
}
