//! A Spot amend cancels first, and Binance ends a whole order list when one member is
//! cancelled, so a listed order is never amended (TEAL-1285).
//! https://github.com/binance/binance-spot-api-docs/blob/master/rest-api.md#cancel-order-list-trade
use support::Options;
mod support;

use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::{Command, Event, Method};
use safe_cex_venue_binance::Variant;
use support::Harness;

const ORDER: &str = "/api/v3/order";
const MESSAGE: &str = "This order was not changed. It is linked to another order on Binance, and moving it would cancel both. To move it, cancel both orders and place them again";
const EXCHANGE_INFO: &str = r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","filters":[{"filterType":"PRICE_FILTER","tickSize":"0.1"},{"filterType":"LOT_SIZE","stepSize":"1","minQty":"1","maxQty":"100"}]}]}"#;

fn row(native: u64, client: &str, kind: &str, price: &str, stop: &str, list: &str) -> String {
    format!(
        r#"{{"symbol":"BTCUSDT","orderId":{native},"clientOrderId":"{client}","price":"{price}","stopPrice":"{stop}","origQty":"7","executedQty":"0","status":"NEW","type":"{kind}","side":"SELL","timeInForce":"GTC"{list}}}"#
    )
}

/// A take profit and stop loss in list 5, an order outside any list, and one without the field.
fn orders() -> String {
    format!(
        "[{},{},{},{}]",
        row(
            12,
            "target",
            "LIMIT_MAKER",
            "11000",
            "0",
            r#","orderListId":5"#
        ),
        row(13, "stop", "STOP_LOSS", "0", "9000", r#","orderListId":5"#),
        row(14, "alone", "LIMIT", "12000", "0", r#","orderListId":-1"#),
        row(15, "unsaid", "LIMIT", "12500", "0", ""),
    )
}

fn spot(orders: &str) -> Harness {
    let mut h = Harness::started(Options {
        variant: Variant::Spot,
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    h.respond("/api/v3/exchangeInfo", 200, EXCHANGE_INFO);
    h.respond("/api/v3/ticker/24hr", 200, r#"[{"symbol":"BTCUSDT","lastPrice":"10000","bidPrice":"9999","askPrice":"10001","priceChangePercent":"0","volume":"1","quoteVolume":"10000"}]"#);
    h.respond("/api/v3/account", 200, r#"{"balances":[]}"#);
    h.respond("/api/v3/openOrders", 200, orders);
    let socket = h.socket("ws-api/v3").unwrap();
    h.event(Event::WsOpened { socket });
    h.answer_open_position_read();
    h.message(
        "ws-api/v3",
        r#"{"id":"tealstreet-user-data-10","status":200,"result":{"subscriptionId":0}}"#,
    );
    h.respond("/api/v3/account", 200, r#"{"balances":[]}"#);
    h.respond("/api/v3/openOrders", 200, orders);
    h.message(
        "ws-api/v3",
        r#"{"id":"tealstreet-user-data-heartbeat-11","status":200,"result":[{"subscriptionId":0}]}"#,
    );
    h
}

fn amend(h: &mut Harness, command: u32, id: &str, price: Option<f64>, amount: Option<f64>) {
    h.event(Event::Command(Command::AmendOrder {
        command,
        id: id.into(),
        price,
        amount,
    }));
}

fn refused(h: &Harness, command: u32, id: &str, price: f64) {
    assert!(h.requests.is_empty(), "sent: {:?}", h.requests);
    let error = h.result(command).expect("refused at once").clone();
    assert_eq!(error.expect_err("refused"), MESSAGE);
    let order = h.engine.store().order(id).unwrap();
    assert_eq!((order.status, order.price), (OrderStatus::Open, price));
}

fn cancels_first(h: &mut Harness, native: u64) {
    let cancel = h.take(ORDER);
    assert_eq!(cancel.method, Method::Delete, "{}", cancel.url);
    assert!(
        cancel.url.contains(&native.to_string()) || cancel.url.contains("origClientOrderId"),
        "{}",
        cancel.url
    );
}

fn event(native: u64, client: &str, list: &str) -> String {
    format!(
        r#"{{"subscriptionId":0,"event":{{"e":"executionReport","i":{native},"s":"BTCUSDT","c":"{client}","S":"SELL","o":"LIMIT_MAKER","X":"NEW","x":"NEW","p":"11500","P":"0","q":"7","z":"0","l":"0","f":"GTC"{list}}}}}"#
    )
}

#[test]
fn either_side_of_a_linked_pair_is_refused_before_anything_is_sent() {
    let mut h = spot(&orders());
    amend(&mut h, 91, "target", Some(11100.0), None);
    refused(&h, 91, "target", 11000.0);
    amend(&mut h, 92, "stop", Some(9100.0), None);
    refused(&h, 92, "stop", 9000.0);
    amend(&mut h, 93, "stop", None, Some(5.0));
    refused(&h, 93, "stop", 9000.0);
}

#[test]
fn a_linked_stop_limit_names_the_pair_rather_than_telling_the_user_to_cancel_one() {
    let pair = format!(
        "[{}]",
        row(
            13,
            "stop",
            "STOP_LOSS_LIMIT",
            "8900",
            "9000",
            r#","orderListId":5"#
        )
    );
    let mut h = spot(&pair);
    amend(&mut h, 91, "stop", Some(9100.0), None);
    refused(&h, 91, "stop", 8900.0);
}

#[test]
fn orders_outside_a_list_still_move() {
    for (id, native) in [("alone", 14), ("unsaid", 15)] {
        let mut h = spot(&orders());
        amend(&mut h, 91, id, Some(12100.0), None);
        cancels_first(&mut h, native);
    }
}

#[test]
fn a_pair_seen_first_on_the_stream_is_refused_too() {
    let mut h = spot("[]");
    h.message("ws-api/v3", &event(21, "streamed", r#","g":7"#));
    h.message("ws-api/v3", &event(22, "single", r#","g":-1"#));
    amend(&mut h, 91, "streamed", Some(11600.0), None);
    refused(&h, 91, "streamed", 11500.0);
    amend(&mut h, 92, "single", Some(11600.0), None);
    cancels_first(&mut h, 22);
}

#[test]
fn a_reused_client_id_takes_its_new_orders_membership() {
    let mut h = spot("[]");
    h.message("ws-api/v3", &event(21, "reused", r#","g":7"#));
    h.message("ws-api/v3", &event(22, "reused", r#","g":-1"#));
    amend(&mut h, 91, "reused", Some(11600.0), None);
    cancels_first(&mut h, 22);
}
