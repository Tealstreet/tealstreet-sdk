//! TEAL-31: a refused Classic modify-order never falls back to a cancel that the
//! replacement cannot survive, and no amend cancels a limit past Bitget's price band.
mod support;

use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::{Command, Outcome};
use serde_json::json;
use support::{CONTRACTS, Harness, POSITION};

const BANDED: &str = r#"{"code":"00000","data":[{"symbol":"BTCUSDT","baseCoin":"BTC","quoteCoin":"USDT","symbolStatus":"normal","minTradeUSDT":"5","pricePlace":"1","priceEndStep":"1","sizeMultiplier":"0.001","minTradeNum":"0.001","maxOrderQty":"120","maxLever":"125","buyLimitPriceRatio":"0.05","sellLimitPriceRatio":"0.05"}]}"#;

fn amend(h: &mut Harness, id: &str, price: f64) {
    h.command(Command::AmendOrder {
        command: 1,
        id: id.into(),
        price: Some(price),
        amount: None,
    });
}

fn cancelled_anything(h: &Harness) -> bool {
    h.requests.iter().any(|r| r.url.contains("cancel"))
}

#[test]
fn a_refused_modify_keeps_the_order_and_never_cancels() {
    // Bitget's documented Classic refusals: price limits and bands, size and value,
    // fills above the new size, gone or finalized orders, preset TP/SL, no change, and
    // codes the docs do not explain. Each would refuse a replacement too, or is unknown.
    for (code, msg) in [
        ("43009", "The current order price exceeds the limit 105"),
        ("43039", "Maximum price limit exceeded 105"),
        ("43040", "Minimum price limit exceeded 95"),
        (
            "40815",
            "The order price is higher than the highest bid price",
        ),
        (
            "40816",
            "The order price is lower than the lowest selling price",
        ),
        ("22006", "limit price > risk price"),
        ("45115", "The price you enter should be a multiple of 1"),
        (
            "43006",
            "The order quantity is less than the minimum transaction quantity",
        ),
        ("45110", "less than the minimum amount 5 USDT"),
        ("40762", "The order size is greater than the max open size"),
        (
            "70218",
            "The transaction quantity of pending orders is higher than the modified quantity",
        ),
        ("43001", "The order does not exist"),
        ("45031", "The order is finalized"),
        (
            "43024",
            "Take profit/stop loss in an existing order, please change it after canceling all",
        ),
        ("40923", "Order size and price have not changed"),
        ("45124", "Please edit and submit again."),
        ("40017", "cannot modify"),
    ] {
        let mut h = Harness::classic();
        amend(&mut h, "1", 95.0);
        h.respond(
            "/modify-order",
            200,
            &json!({"code":code,"msg":msg,"data":null}).to_string(),
        );
        assert!(
            !cancelled_anything(&h),
            "{code} cancelled: {:?}",
            h.requests
        );
        let error = h.done[0].1.clone().unwrap_err();
        assert!(
            error.starts_with("Your BTCUSDT order was not changed: Bitget"),
            "{code}: {error}"
        );
        assert!(error.contains(msg), "{code}: {error}");
        assert_eq!(h.failures[0].outcome, Some(Outcome::Rejected), "{code}");
        assert_eq!(
            h.engine.store().order("1").unwrap().status,
            OrderStatus::Open,
            "{code}"
        );
    }
}

#[test]
fn a_refused_modify_over_http_400_keeps_the_order_too() {
    let mut h = Harness::classic();
    amend(&mut h, "1", 95.0);
    h.respond(
        "/modify-order",
        400,
        r#"{"code":"43009","msg":"The current order price exceeds the limit 105","data":null}"#,
    );
    assert!(!cancelled_anything(&h), "{:?}", h.requests);
    assert!(
        h.done[0]
            .1
            .clone()
            .unwrap_err()
            .starts_with("Your BTCUSDT order was not changed")
    );
}

#[test]
fn only_a_not_live_refusal_falls_back_to_cancel_and_replace() {
    let mut h = Harness::classic();
    amend(&mut h, "1", 95.0);
    h.respond(
        "/modify-order",
        200,
        r#"{"code":"40922","msg":"Only work order modifications are allowed","data":null}"#,
    );
    let cancel = h.take("/batch-cancel-orders");
    h.reply(
        cancel.id,
        200,
        r#"{"code":"00000","data":{"successList":[{"orderId":"1"}],"failureList":[]}}"#,
    );
    let place = h.take("/batch-place-order");
    let body: serde_json::Value = serde_json::from_str(place.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["orderList"][0]["price"], "95");
}

#[test]
fn a_classic_modify_past_the_published_band_is_refused_before_any_write() {
    // TICKERS: last 100, index 99; a 5% buy band from the lower reference is 103.95.
    let mut h = Harness::classic_with(BANDED);
    h.requests.clear();
    amend(&mut h, "1", 104.0);
    let error = h.done[0].1.clone().unwrap_err();
    assert!(
        error.starts_with(
            "Your BTCUSDT order was not changed: Bitget refuses a buy limit above 103.95"
        ),
        "{error}"
    );
    assert_eq!(h.failures[0].outcome, Some(Outcome::NotSent));
    assert!(
        h.requests
            .iter()
            .all(|r| r.method == safe_cex_engine::Method::Get),
        "{:?}",
        h.requests
    );

    let mut h = Harness::classic_with(BANDED);
    amend(&mut h, "1", 103.0);
    h.take("/modify-order");
}

#[test]
fn a_cancel_replace_amend_past_the_band_is_refused_before_the_cancel() {
    // A limit with preset TP/SL amends by cancel-replace; a sell band from the higher reference is 95.
    let mut h = Harness::classic_with(BANDED);
    h.private_message(
        &json!({"arg":{"channel":"orders"},"action":"snapshot","data":[{"orderId":"7","symbol":"BTCUSDT","size":"1","baseVolume":"0","price":"110","side":"sell","orderType":"limit","status":"live","presetStopLossPrice":"130"}]}).to_string(),
    );
    amend(&mut h, "7", 94.0);
    let error = h.done[0].1.clone().unwrap_err();
    assert!(
        error.contains("Bitget refuses a sell limit below 95"),
        "{error}"
    );
    assert_eq!(h.failures[0].outcome, Some(Outcome::NotSent));
    assert!(!cancelled_anything(&h), "{:?}", h.requests);
}

#[test]
fn a_uta_amend_past_the_band_is_refused_before_the_cancel() {
    let mut h = Harness::private_started_with(BANDED);
    h.respond(
        "/account/settings",
        200,
        r#"{"code":"00000","data":{"holdMode":"one_way_mode"}}"#,
    );
    h.respond(
        "/current-position",
        200,
        &POSITION
            .replace("\"data\":[", "\"data\":{\"list\":[")
            .replace("]}", "]}}"),
    );
    h.respond(
        "/account/assets",
        200,
        r#"{"code":"00000","data":{"accountEquity":"1000","effEquity":"900","unrealisedPnl":"0"}}"#,
    );
    h.respond(
        "/unfilled-orders",
        200,
        r#"{"code":"00000","data":{"list":[{"category":"usdt-futures","orderId":"1","symbol":"BTCUSDT","qty":"2","price":"90","side":"buy","orderType":"limit","orderStatus":"new"}]}}"#,
    );
    while h
        .requests
        .iter()
        .any(|r| r.url.contains("/unfilled-strategy-orders"))
    {
        h.respond(
            "/unfilled-strategy-orders",
            200,
            r#"{"code":"00000","data":[]}"#,
        );
    }
    h.login();
    assert!(h.engine.store().order("1").is_some());
    amend(&mut h, "1", 110.0);
    let error = h.done[0].1.clone().unwrap_err();
    assert!(
        error.contains("Bitget refuses a buy limit above 103.95"),
        "{error}"
    );
    assert_eq!(h.failures[0].outcome, Some(Outcome::NotSent));
    assert!(!cancelled_anything(&h), "{:?}", h.requests);
}

#[test]
fn without_a_published_band_nothing_is_guessed() {
    assert!(!CONTRACTS.contains("LimitPriceRatio"));
    let mut h = Harness::classic();
    amend(&mut h, "1", 104.0);
    h.take("/modify-order");
}
