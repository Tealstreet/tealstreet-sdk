//! A partly filled order's resize and price move are both edited in place; a
//! resize sends the new total, fills included.
mod support;
use safe_cex_engine::{Command, Event, Outcome};
use support::*;

/// The native edit a resize sends: amend-order's `newSize` is the new total,
/// which BloFin says may not be less than the filled size.
fn resize_body(seed: &[&str], amount: Option<f64>) -> serde_json::Value {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    for frame in seed {
        h.ws(frame);
    }
    h.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: "12".into(),
            price: Some(61000.0),
            amount,
        }),
    );
    h.collect();
    assert!(!h.pending.iter().any(|r| r.url.contains("cancel")));
    let r = h.take("amend-order");
    serde_json::from_str(r.body.as_ref().unwrap()).unwrap()
}

const PARTIAL: &str = r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"6","filledSize":"2","price":"60000","state":"partially_filled"}]}"#;

#[test]
fn a_price_edit_moves_the_order_in_place() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(PARTIAL);
    h.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: "12".into(),
            price: Some(61000.0),
            amount: None,
        }),
    );
    h.collect();
    let r = h.take("amend-order");
    let body: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    assert_eq!(
        body,
        serde_json::json!({"instId":"BTC-USDT","orderId":"12","newPrice":"61000"})
    );
    assert!(!h.pending.iter().any(|r| r.url.contains("cancel")));
}

#[test]
fn an_edit_growing_the_total_sends_the_new_total() {
    assert_eq!(resize_body(&[PARTIAL], Some(8.0))["newSize"], "8");
}

const LIVE: &str = r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"6","filledSize":"0","price":"60000","state":"live"}]}"#;

/// A fill seen after the order was placed changes nothing sent: the total is the total.
#[test]
fn a_fill_seen_after_placement_still_sends_the_new_total() {
    assert_eq!(resize_body(&[LIVE, PARTIAL], Some(7.0))["newSize"], "7");
}

#[test]
fn a_total_that_rounds_down_to_the_fill_is_refused_before_sending() {
    // 2.04 clears the 2 filled, but the 0.1 lot step sends 2: no remainder.
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(PARTIAL);
    h.requests.clear();
    h.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: "12".into(),
            price: Some(61000.0),
            amount: Some(2.04),
        }),
    );
    h.collect();
    assert!(h.requests.is_empty(), "{:?}", h.requests);
    assert_eq!(h.failures.last().unwrap().outcome, Some(Outcome::NotSent));
}
