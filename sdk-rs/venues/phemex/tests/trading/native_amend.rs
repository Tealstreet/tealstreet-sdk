//! A plain resting limit moves with one native `PUT /g-orders/replace`, so a
//! refused edit never cancels it first (TEAL-29). Bodies follow the live
//! DOGEUSDT capture of 2026-12-01.
use super::*;

fn plain(e: &mut Engine<PhemexPerpetuals>) {
    let mut old = order("old");
    old.time_in_force = Some(TimeInForce::GoodTillCancel);
    e.store_mut().upsert_order(old);
}

fn amend(e: &mut Engine<PhemexPerpetuals>, price: Option<f64>, amount: Option<f64>) -> Vec<Action> {
    command(
        e,
        Command::AmendOrder {
            command: 1,
            id: "old".into(),
            price,
            amount,
        },
    )
}

/// The live accepted answer: the same orderID, PendingReplace.
fn replaced(price: &str, qty: &str) -> Value {
    json!({"code":0,"msg":"","data":{"bizError":0,"orderID":"old","clOrdID":"old","symbol":"BTCUSDT","side":"Buy","orderType":"Limit","priceRp":price,"orderQtyRq":qty,"timeInForce":"GoodTillCancel","cumQtyRq":"0","leavesQtyRq":qty,"execStatus":"PendingReplace","ordStatus":"New"}})
}

#[test]
fn a_plain_limit_price_move_is_one_native_replace() {
    let mut e = engine();
    plain(&mut e);
    let a = amend(&mut e, Some(67900.), None);
    let w = writes(&a);
    assert_eq!(w.len(), 1, "one write, no cancel");
    assert_eq!(w[0].method, Method::Put);
    assert!(w[0].url.contains("/g-orders/replace?"), "{}", w[0].url);
    assert_eq!(p(&w[0], "orderID").as_deref(), Some("old"));
    assert_eq!(p(&w[0], "symbol").as_deref(), Some("BTCUSDT"));
    assert_eq!(p(&w[0], "posSide").as_deref(), Some("Merged"));
    assert_eq!(p(&w[0], "priceRp").as_deref(), Some("67900"));
    assert_eq!(p(&w[0], "orderQtyRq"), None, "a price move keeps the size");
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    assert!(writes(&a).is_empty());
    assert!(done(&a).is_ok(), "{:?}", done(&a));
    assert_eq!(e.store().order("old").unwrap().status, OrderStatus::Open);
}

/// Live: 11001 TE_NO_ENOUGH_AVAILABLE_BALANCE with data null, and the order kept resting.
#[test]
fn a_refused_replace_leaves_the_order_and_is_rejected() {
    let mut e = engine();
    plain(&mut e);
    let a = amend(&mut e, None, Some(0.9));
    let w = writes(&a);
    assert_eq!(p(&w[0], "orderQtyRq").as_deref(), Some("0.9"));
    let a = respond(
        &mut e,
        &w[0],
        json!({"code":11001,"msg":"TE_NO_ENOUGH_AVAILABLE_BALANCE","data":null}),
    );
    assert!(writes(&a).is_empty(), "nothing follows a refusal");
    let error = failure(&a);
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
    assert!(
        error
            .message
            .contains("BTCUSDT limit order was not changed")
            && error.message.contains("TE_NO_ENOUGH_AVAILABLE_BALANCE"),
        "{}",
        error.message
    );
    assert_eq!(e.store().order("old").unwrap().status, OrderStatus::Open);
}

#[test]
fn an_answer_naming_another_order_is_unknown_and_never_resent() {
    let mut e = engine();
    plain(&mut e);
    let a = amend(&mut e, Some(67900.), None);
    let w = writes(&a);
    let mut other = replaced("67900", "0.1");
    other["data"]["orderID"] = json!("someone-else");
    let a = respond(&mut e, &w[0], other);
    assert!(writes(&a).is_empty());
    assert_eq!(failure(&a).outcome, Some(safe_cex_engine::Outcome::Unknown));
}

#[test]
fn a_hedged_close_replaces_on_its_position_side() {
    let (mut e, socket) = authenticated("Hedged");
    ws_orders(
        &mut e,
        socket,
        vec![json!({
            "orderID":"old","symbol":"BTCUSDT","side":"Sell","posSide":"Long","ordType":"Limit",
            "ordStatus":"New","orderQty":"0.1","cumQty":"0","leavesQty":"0.1","priceRp":"69000",
            "timeInForce":"GoodTillCancel","transactTimeNs":1_900_000_000_u64,"reduceOnly":false
        })],
    );
    let a = amend(&mut e, Some(70000.), None);
    let w = writes(&a);
    assert_eq!(w.len(), 1);
    assert!(w[0].url.contains("/g-orders/replace?"), "{}", w[0].url);
    assert_eq!(p(&w[0], "posSide").as_deref(), Some("Long"));
}

#[test]
fn a_partly_filled_limit_moves_its_price_in_place() {
    let mut e = engine();
    let mut old = order("old");
    old.filled = 0.04;
    old.remaining = 0.06;
    e.store_mut().upsert_order(old);
    let a = amend(&mut e, Some(67900.), None);
    let w = writes(&a);
    assert_eq!(w.len(), 1);
    assert!(w[0].url.contains("/g-orders/replace?"), "{}", w[0].url);
    assert_eq!(p(&w[0], "orderQtyRq"), None);
}

/// Phemex does not say whether `orderQtyRq` counts fills, so a partly filled
/// resize keeps the cancel and re-place rather than guess.
#[test]
fn a_partly_filled_resize_keeps_the_replacement_path() {
    let mut e = engine();
    let mut old = order("old");
    old.filled = 0.04;
    old.remaining = 0.06;
    e.store_mut().upsert_order(old);
    let a = amend(&mut e, None, Some(0.2));
    let w = writes(&a);
    assert!(!w[0].url.contains("/g-orders/replace"), "{}", w[0].url);
}
