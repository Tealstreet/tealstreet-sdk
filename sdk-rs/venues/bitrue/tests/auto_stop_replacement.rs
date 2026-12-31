//! Auto stop loss on Bitrue (TEAL-547): the stop carries the caller's ownership tag through the
//! conditional create and a reload, and placing its replacement never touches the stop already resting.
mod support;
use safe_cex_engine::model::*;
use safe_cex_engine::{Event, HttpRequest, Method};
use support::trading::*;

/// A tagged auto stop ID as NX mints it for Bitrue: `tsasl` + alphanumerics, under 32 characters.
const OLD_TAG: &str = "tsaslOldStop0123456789abcd";
const NEW_TAG: &str = "tsaslNewStop0123456789abcd";

fn long_position(h: &mut Harness) {
    h.e.store_mut().set_positions(vec![Position {
        id: "E-BTC-USDT".into(),
        symbol: "E-BTC-USDT".into(),
        side: PositionSide::Long,
        entry_price: 2000.0,
        notional: 20.0,
        leverage: 20.0,
        margin_type: Some(MarginType::Cross),
        position_mode: Some(PositionMode::Oneway),
        unrealized_pnl: 0.0,
        realized_pnl: None,
        contracts: 0.01,
        liquidation_price: 0.0,
        margin_size: None,
        last_update: None,
    }]);
}

fn conditional_row(order_id: u64, client: &str, trigger: f64) -> String {
    format!(
        r#"{{"orderId":{order_id},"clientOrderId":"{client}","contractName":"E-BTC-USDT","type":"MARKET","side":"SELL","status":"INIT","action":"CLOSE","origQty":0.01,"executedQty":0,"triggerPrice":{trigger},"triggerType":1,"triggerPriceType":2,"conditionOrder":true}}"#
    )
}

/// The old auto stop, resting on the venue and in the store.
fn resting_old_stop(h: &mut Harness) {
    h.e.store_mut().upsert_order(Order {
        id: "111".into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "E-BTC-USDT".into(),
        kind: OrderType::StopLoss,
        side: OrderSide::Sell,
        price: 1800.0,
        amount: 0.01,
        filled: 0.0,
        remaining: 0.01,
        reduce_only: true,
        close: None,
        client_order_id: Some(OLD_TAG.into()),
        time_in_force: None,
        last_update: 0.0,
        trigger_type: Some(StopTriggerType::MarkPrice),
        take_profit: None,
        stop_loss: None,
        extra: None,
    });
}

fn place_new_stop(h: &mut Harness) -> HttpRequest {
    h.place(&format!(
        r#"[{{"symbol":"E-BTC-USDT","type":"stop_market","side":"sell","amount":0.01,"price":1850,"triggerPrice":1850,"reduceOnly":true,"clientOrderId":"{NEW_TAG}"}}]"#
    ));
    let create = h.take(Method::Post, "/fapi/v2/order");
    let row = body(&create);
    assert_eq!(row["clientOrderId"], NEW_TAG);
    assert_eq!(row["conditionOrder"], true);
    assert_eq!(row["open"], "CLOSE");
    create
}

fn no_cancel_sent(h: &Harness) {
    assert!(
        !h.requests.iter().any(|r| r.url.contains("/fapi/v2/cancel")),
        "placing a replacement stop must never cancel: {:?}",
        h.requests
    );
}

fn old_stop_live(h: &Harness) {
    let old =
        h.e.store()
            .orders()
            .iter()
            .find(|o| o.id == "111")
            .expect("the old stop row");
    assert_eq!(old.status, OrderStatus::Open);
    assert_eq!(old.client_order_id.as_deref(), Some(OLD_TAG));
}

/// Answers every pending open-order read with `body`, oldest first, until none is owed.
fn answer_censuses(h: &mut Harness, body: &str) {
    while let Some(index) = h
        .requests
        .iter()
        .position(|r| r.method == Method::Get && r.url.contains("/fapi/v2/openOrders"))
    {
        let read = h.requests.remove(index);
        h.reply(read, body);
    }
}

#[test]
fn the_tag_survives_the_conditional_create_and_a_reload() {
    let mut h = Harness::new();
    long_position(&mut h);
    h.place(&format!(
        r#"[{{"symbol":"E-BTC-USDT","type":"stop_market","side":"sell","amount":0.01,"price":1800,"triggerPrice":1800,"reduceOnly":true,"clientOrderId":"{OLD_TAG}"}}]"#
    ));
    let create = h.take(Method::Post, "/fapi/v2/order");
    assert_eq!(body(&create)["clientOrderId"], OLD_TAG);
    // Bitrue's create ack carries no usable conditional ID; the census finds the row by the tag.
    h.reply(create, r#"{"code":"0","data":{"orderId":123}}"#);
    answer_censuses(
        &mut h,
        &format!(
            r#"{{"code":"0","data":[{}]}}"#,
            conditional_row(456, OLD_TAG, 1800.0)
        ),
    );
    let placed = h.e.store().orders().iter().find(|o| o.id == "456").cloned();
    assert_eq!(
        placed.and_then(|o| o.client_order_id).as_deref(),
        Some(OLD_TAG)
    );

    // A reload (another device, or the same page later) reads the tag back from the open-order list.
    let mut reloaded = Harness::new();
    answer_censuses(
        &mut reloaded,
        &format!(
            r#"{{"code":"0","data":[{}]}}"#,
            conditional_row(456, OLD_TAG, 1800.0)
        ),
    );
    let row = reloaded
        .e
        .store()
        .orders()
        .iter()
        .find(|o| o.id == "456")
        .cloned()
        .expect("the reloaded stop");
    assert_eq!(row.client_order_id.as_deref(), Some(OLD_TAG));
    assert_eq!(row.kind, OrderType::StopLoss);
    assert!(row.reduce_only);
}

#[test]
fn a_replacement_stop_rests_beside_the_old_one_before_any_cancel() {
    let mut h = Harness::new();
    long_position(&mut h);
    resting_old_stop(&mut h);
    let create = place_new_stop(&mut h);
    no_cancel_sent(&h);
    h.reply(create, r#"{"code":"0","data":{"orderId":124}}"#);
    answer_censuses(
        &mut h,
        &format!(
            r#"{{"code":"0","data":[{},{}]}}"#,
            conditional_row(111, OLD_TAG, 1800.0),
            conditional_row(457, NEW_TAG, 1850.0)
        ),
    );
    assert!(!h.failed(), "{:?}", h.notices);
    no_cancel_sent(&h);
    old_stop_live(&h);
    let new = h.e.store().orders().iter().find(|o| o.id == "457").cloned();
    assert_eq!(
        new.and_then(|o| o.client_order_id).as_deref(),
        Some(NEW_TAG)
    );
}

#[test]
fn a_refused_replacement_leaves_the_old_stop_live_and_uncancelled() {
    let mut h = Harness::new();
    long_position(&mut h);
    resting_old_stop(&mut h);
    let create = place_new_stop(&mut h);
    h.reply(
        create,
        r#"{"code":"-2017","msg":"insufficient balance","data":null}"#,
    );
    answer_censuses(
        &mut h,
        &format!(
            r#"{{"code":"0","data":[{}]}}"#,
            conditional_row(111, OLD_TAG, 1800.0)
        ),
    );
    assert!(h.failed(), "the refused replacement is reported");
    assert_eq!(h.writes(), 0, "nothing is resent and nothing is cancelled");
    no_cancel_sent(&h);
    old_stop_live(&h);
}

#[test]
fn a_lost_replacement_leaves_the_old_stop_live_and_is_never_resent() {
    let mut h = Harness::new();
    long_position(&mut h);
    resting_old_stop(&mut h);
    let create = place_new_stop(&mut h);
    h.handle(
        110.0,
        Event::HttpFailed {
            request: create.id,
            error: "response lost after acceptance",
        },
    );
    h.collect();
    answer_censuses(
        &mut h,
        &format!(
            r#"{{"code":"0","data":[{}]}}"#,
            conditional_row(111, OLD_TAG, 1800.0)
        ),
    );
    assert_eq!(
        h.writes(),
        0,
        "an unknown outcome is neither resent nor followed by a cancel"
    );
    no_cancel_sent(&h);
    old_stop_live(&h);
}
