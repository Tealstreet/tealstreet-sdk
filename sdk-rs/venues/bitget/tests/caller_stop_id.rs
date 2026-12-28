//! TEAL-550: a caller's client order ID on one standalone stop-loss or take-profit goes
//! out verbatim as its `clientOid`, so Auto SL can recognise its own stops. Live
//! 2026-12-13 on a UTA account (DOGEUSDT, hedge mode): `place-strategy-order` type
//! `tpsl` acked the caller's `clientOid`, and `unfilled-strategy-orders` and the
//! `strategy-order` topic returned it. Classic `place-tpsl-order` documents the same
//! `clientOid`; the team account is UTA-only, so that route is not measured live.
mod support;

use safe_cex_engine::{Command, Event, Outcome, model::*};
use safe_cex_venue_bitget::Product;
use serde_json::{Value, json};
use support::*;

const CALLER: &str = "tsaslOyf5ZhzsOZVnDm8PJ89fS3cA5Hk";

fn ready(product: Product, uta: bool, strategies: &str, plans: &str) -> Harness {
    let mut h = Harness::started(FixtureOptions {
        product,
        key: Some("key".into()),
        secret: Some("secret".into()),
        passphrase: Some("pass".into()),
        ..Default::default()
    });
    let quote = match product {
        Product::Usdt => "USDT",
        Product::Usdc => "USDC",
        Product::Inverse => "USD",
    };
    h.respond("/contracts", 200, &CONTRACTS.replace("USDT", quote));
    h.respond("/tickers", 200, &TICKERS.replace("USDT", quote));
    for (socket, _) in h.sockets.clone() {
        h.event(Event::WsOpened { socket });
    }
    h.respond(
        "/account/settings",
        200,
        if uta {
            r#"{"code":"00000","data":{"holdMode":"one_way_mode"}}"#
        } else {
            r#"{"code":"40084","data":null}"#
        },
    );
    if uta {
        h.respond(
            "/current-position",
            200,
            &POSITION
                .replace("USDT", quote)
                .replace("\"data\":[", "\"data\":{\"list\":[")
                .replace("]}", "]}}"),
        );
        h.respond("/account/assets", 200, r#"{"code":"00000","data":{"accountEquity":"1000","effEquity":"900","unrealisedPnl":"0"}}"#);
        h.respond(
            "/unfilled-orders",
            200,
            r#"{"code":"00000","data":{"list":[]}}"#,
        );
        while let Some(i) = h
            .requests
            .iter()
            .position(|r| r.url.contains("/unfilled-strategy-orders"))
        {
            let r = h.requests.remove(i);
            let body = if r.url.contains("type=tpsl") {
                format!(r#"{{"code":"00000","data":[{strategies}]}}"#)
            } else {
                r#"{"code":"00000","data":[]}"#.into()
            };
            h.reply(r.id, 200, &body);
        }
    } else {
        h.respond("/all-position", 200, &POSITION.replace("USDT", quote));
        let coin = match product {
            Product::Usdt => "USDT",
            Product::Usdc => "USDC",
            Product::Inverse => "BTC",
        };
        h.respond("/account/accounts", 200, &ACCOUNT.replace("USDT", coin));
        h.respond(
            "/orders-pending",
            200,
            r#"{"code":"00000","data":{"entrustedList":[]}}"#,
        );
        h.respond(
            "planType=profit_loss",
            200,
            &format!(r#"{{"code":"00000","data":{{"entrustedList":[{plans}]}}}}"#),
        );
        h.respond("planType=track_plan", 200, r#"{"code":"00000","data":[]}"#);
    }
    h.login();
    h.requests.clear();
    h
}

fn place(h: &mut Harness, mut value: Value) {
    value["symbol"] = json!(h.engine.store().markets()[0].symbol);
    h.command(Command::PlaceOrders {
        command: 501,
        orders: vec![serde_json::from_value(value).unwrap()],
    });
}

fn sent(h: &mut Harness, path: &str) -> Value {
    let r = h.take(path);
    serde_json::from_str(r.body.as_deref().unwrap()).unwrap()
}

fn carries(h: &Harness, id: &str) -> bool {
    h.engine
        .store()
        .orders()
        .iter()
        .any(|o| matches!(o.kind, OrderType::StopLoss) && o.client_order_id.as_deref() == Some(id))
}

#[test]
fn a_uta_stop_sends_the_caller_id_as_its_strategy_client_oid() {
    for amount in [0.01, 0.0] {
        let mut h = ready(Product::Usdt, true, "", "");
        place(
            &mut h,
            json!({"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":amount,"price":80,"clientOrderId":CALLER}),
        );
        let body = sent(&mut h, "/place-strategy-order");
        assert_eq!(body["clientOid"], CALLER, "{body}");
        assert_eq!(body["type"], "tpsl");
        assert_eq!(body["stopLoss"], "80");
    }
}

#[test]
fn a_classic_stop_or_take_profit_sends_the_caller_id_as_its_plan_client_oid() {
    for product in [Product::Usdt, Product::Usdc, Product::Inverse] {
        for (kind, amount, plan) in [
            ("stop_market", 0.01, "loss_plan"),
            ("stop_market", 0.0, "pos_loss"),
            ("take_profit_market", 0.0, "pos_profit"),
        ] {
            let mut h = ready(product, false, "", "");
            place(
                &mut h,
                json!({"symbol":"BTCUSDT","type":kind,"side":"sell","amount":amount,"price":80,"clientOrderId":CALLER}),
            );
            let body = sent(&mut h, "/place-tpsl-order");
            assert_eq!(body["clientOid"], CALLER, "{product:?} {kind}: {body}");
            assert_eq!(body["planType"], plan, "{product:?} {kind}: {body}");
        }
    }
}

#[test]
fn other_stop_shapes_still_refuse_a_caller_id_before_any_write() {
    for uta in [true, false] {
        for shape in [
            json!({"type":"trailing_stop_market","side":"sell","amount":0.01,"price":80}),
            json!({"type":"stop_market","side":"sell","amount":0.01,"price":80,"triggerPrice":79}),
            json!({"type":"limit","side":"buy","amount":0.01,"price":90,"stopLoss":80}),
        ] {
            let mut h = ready(Product::Usdt, uta, "", "");
            let mut value = shape.clone();
            value["clientOrderId"] = json!(CALLER);
            place(&mut h, value);
            assert!(h.requests.is_empty(), "{shape}: {:?}", h.requests);
            let error = h.failures.last().expect("refusal before send");
            assert_eq!(error.outcome, Some(Outcome::NotSent), "{shape}");
        }
    }
}

/// Rows trimmed from the live capture, renamed to the fixture market.
#[test]
fn a_uta_stop_row_carries_its_client_oid_from_rest_and_ws() {
    let rest = r#"{"orderId":"1515991530380705823","clientOid":"tsaslOyf5ZhzsOZVnDm8PJ89fS3cA5Hk","symbol":"BTCUSDT","category":"USDT-FUTURES","qty":"0.01","posSide":"long","side":"sell","tpTriggerBy":"market","slTriggerBy":"mark","takeProfit":"","stopLoss":"80","tpOrderType":"market","slOrderType":"market","createdTime":"1797166467280","updatedTime":"1797166467290","marginMode":"crossed","type":"tpsl","status":"pending"}"#;
    let mut h = ready(Product::Usdt, true, rest, "");
    assert!(carries(&h, CALLER), "{:?}", h.engine.store().orders());
    h.private_message(r#"{"action":"snapshot","arg":{"instType":"UTA","topic":"strategy-order"},"data":[{"type":"tpsl","category":"usdt-futures","symbol":"BTCUSDT","orderId":"1515991530380705824","clientOid":"tsaslWsRowCaller000000000000000","qty":"0.01","side":"sell","posSide":"long","reduceOnly":"true","status":"pending","createdTime":"1797166467280","updatedTime":"1797166467283","tpTriggerBy":"market","slTriggerBy":"mark","takeProfit":"","stopLoss":"81","tpOrderType":"market","slOrderType":"market"}],"ts":1797166467282}"#);
    assert!(
        carries(&h, "tsaslWsRowCaller000000000000000"),
        "{:?}",
        h.engine.store().orders()
    );
}

#[test]
fn a_classic_plan_row_carries_its_client_oid_from_rest_and_ws() {
    let rest = r#"{"orderId":"plan1","clientOid":"tsaslClassicRestRow000000000000","symbol":"BTCUSDT","size":"0","triggerPrice":"80","side":"sell","holdSide":"long","planType":"pos_loss","planStatus":"live"}"#;
    let mut h = ready(Product::Usdt, false, "", rest);
    assert!(
        carries(&h, "tsaslClassicRestRow000000000000"),
        "{:?}",
        h.engine.store().orders()
    );
    h.private_message(r#"{"arg":{"channel":"orders-algo"},"data":[{"orderId":"plan2","clientOid":"tsaslClassicWsRow00000000000000","symbol":"BTCUSDT","size":"0.01","triggerPrice":"79","side":"sell","holdSide":"long","planType":"loss_plan","status":"live"}]}"#);
    assert!(
        carries(&h, "tsaslClassicWsRow00000000000000"),
        "{:?}",
        h.engine.store().orders()
    );
}

/// TEAL-1297: the stop Bitget makes for the filled part of an entry, as listed live 2026-12-28. Its
/// client ID is its own order ID and nothing names the entry, so a fresh start knows only this row.
#[test]
fn an_entrys_own_stop_is_an_ordinary_stop_from_a_fresh_start() {
    let row = r#"{"orderId":"1521248252988997729","clientOid":"1521248252988997729","symbol":"BTCUSDT","category":"USDT-FUTURES","qty":"0.23","posSide":"long","side":"sell","tpTriggerBy":"market","slTriggerBy":"market","takeProfit":"","stopLoss":"80","tpOrderType":"market","slOrderType":"market","tpLimitPrice":"","slLimitPrice":"","createdTime":"1798419767615","updatedTime":"1798419767626","marginMode":"crossed","type":"tpsl","status":"pending"}"#;
    let id = "1521248252988997729";
    let mut h = ready(Product::Usdt, true, row, "");
    let stop = h.engine.store().order(id).expect("listed").clone();
    assert_eq!((stop.kind, stop.price), (OrderType::StopLoss, 80.0));
    assert_eq!((stop.amount, stop.parent_id), (0.23, None));
    assert!(
        !stop
            .client_order_id
            .unwrap_or_default()
            .starts_with("tsasl")
    );

    // The rest of its entry is cancelled: the stop for the filled part stays.
    let entry = |status: &str| {
        json!({"arg":{"topic":"order"},"action":"snapshot","data":[{"category":"usdt-futures","orderId":"entry","symbol":"BTCUSDT","qty":"0.38","cumExecQty":"0.23","avgPrice":"90","price":"90","side":"buy","posSide":"long","orderType":"limit","orderStatus":status,"stoploss":"80"}]}).to_string()
    };
    h.private_message(&entry("partially_filled"));
    h.private_message(&entry("cancelled"));
    assert_eq!(h.engine.store().order(id).map(|o| o.amount), Some(0.23));

    h.event(Event::Command(Command::AmendOrder {
        command: 5,
        id: id.into(),
        price: Some(75.0),
        amount: None,
    }));
    let request = h.take("/modify-strategy-order");
    let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(
        (&body["orderId"], &body["stopLoss"]),
        (&json!(id), &json!("75"))
    );
    let reply = json!({"code":"00000","data":{"orderId":id}}).to_string();
    h.reply(request.id, 200, &reply);

    h.event(Event::Command(Command::CancelOrders {
        command: 6,
        ids: vec![id.into()],
    }));
    let request = h.take("/cancel-strategy-order");
    let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    // Both IDs are the same number, so it goes out as the client ID; Bitget takes that (live).
    assert_eq!(body["clientOid"], id);
}
