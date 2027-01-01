//! The read between a replacement's cancel and its place (Sentry ECJ): an
//! order that does not yet read as cancelled is read again before the edit
//! gives up, so a cancel BloFin has not finished is never reported as a loss.
#[allow(dead_code)]
mod support;
use safe_cex_engine::{Action, Command, Event, Notice};
use support::*;

fn failure(h: &Harness) -> Option<safe_cex_engine::VenueError> {
    h.actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { error, .. }) => Some(error.clone()),
        _ => None,
    })
}

/// A buy limit entry 4/10 filled with TP 65000 and SL 55000; its stop is edited,
/// which BloFin cannot do in place, and the cancel lands.
fn cancelled_for_replacement(h: &mut Harness) {
    h.modes();
    h.reply("account/positions", r#"{"code":"0","data":[]}"#);
    h.reply(
        "balances",
        r#"{"code":"0","data":[{"balance":"1000","available":"1000","frozen":"0"}]}"#,
    );
    h.reply("orders-pending", r#"{"code":"0","data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"4","price":"60000","state":"partially_filled","tpTriggerPrice":"65000","slTriggerPrice":"55000"}]}"#);
    for path in [
        "orders-pending",
        "orders-tpsl-pending",
        "orders-algo-pending",
    ] {
        h.reply(path, r#"{"code":"0","data":[]}"#);
    }
    h.e.store_mut().update_ticker("BTCUSDT", |t| {
        t.mark = 60010.0;
        t.last = 60005.0;
        t.index = 60000.0;
    });
    h.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: "12__stop_loss".into(),
            price: Some(56000.0),
            amount: None,
        }),
    );
    h.collect();
    h.reply(
        "cancel-batch-orders",
        r#"{"code":"0","data":[{"orderId":"12","code":"0","msg":null}]}"#,
    );
    fire_next_timer(h);
}

fn fire_next_timer(h: &mut Harness) {
    let (timer, at) = h
        .actions
        .iter()
        .rev()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms > h.now => Some((*timer, *at_ms)),
            _ => None,
        })
        .expect("a pause before the next read");
    h.handle(at, Event::TimerFired { timer });
    h.collect();
}

const LIVE: &str = r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","state":"partially_filled","filledSize":"4"}}"#;
const CANCELLED: &str = r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","state":"canceled","filledSize":"4"}}"#;

#[test]
fn an_order_still_reading_live_is_read_again_before_its_replacement() {
    let mut h = Harness::new();
    cancelled_for_replacement(&mut h);
    h.reply("order-detail", LIVE);
    assert!(
        failure(&h).is_none(),
        "{:?}",
        failure(&h).map(|e| e.message)
    );
    assert!(!h.pending.iter().any(|r| r.url.contains("batch-orders")));
    fire_next_timer(&mut h);
    h.reply("order-detail", CANCELLED);
    let replacement = h.take("batch-orders");
    let body: serde_json::Value =
        serde_json::from_str(replacement.body.as_deref().unwrap()).unwrap();
    assert_eq!(body[0]["slTriggerPrice"], "56000");
    assert!(body[0].get("attachAlgoOrders").is_none(), "{body}");
}

#[test]
fn an_order_not_yet_found_is_read_again_before_its_replacement() {
    let mut h = Harness::new();
    cancelled_for_replacement(&mut h);
    h.reply(
        "order-detail",
        r#"{"code":"102068","msg":"Order does not exist","data":null}"#,
    );
    assert!(
        failure(&h).is_none(),
        "{:?}",
        failure(&h).map(|e| e.message)
    );
    fire_next_timer(&mut h);
    h.reply("order-detail", CANCELLED);
    h.take("batch-orders");
}

#[test]
fn an_order_that_never_reads_cancelled_fails_after_bounded_reads_without_a_replacement() {
    let mut h = Harness::new();
    cancelled_for_replacement(&mut h);
    for _ in 0..2 {
        h.reply("order-detail", LIVE);
        assert!(failure(&h).is_none());
        fire_next_timer(&mut h);
    }
    h.reply("order-detail", LIVE);
    let error = failure(&h).expect("the reads ran out");
    assert!(
        error.message.contains("verification failed"),
        "{}",
        error.message
    );
    assert!(
        !h.pending
            .iter()
            .any(|r| r.url.contains("batch-orders") || r.url.contains("order-detail")),
        "no replacement and no further read: {:?}",
        h.pending.iter().map(|r| &r.url).collect::<Vec<_>>()
    );
}

#[test]
fn a_cancelled_order_with_new_fills_aborts_without_another_read() {
    let mut h = Harness::new();
    cancelled_for_replacement(&mut h);
    h.reply(
        "order-detail",
        r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","state":"partially_canceled","filledSize":"5"}}"#,
    );
    assert!(
        failure(&h).is_some(),
        "a fill after the plan is never replaced"
    );
    assert!(
        !h.pending
            .iter()
            .any(|r| r.url.contains("batch-orders") || r.url.contains("order-detail"))
    );
}

#[test]
fn a_live_read_with_new_fills_aborts_before_a_stale_cancelled_read() {
    let mut h = Harness::new();
    cancelled_for_replacement(&mut h);
    h.reply(
        "order-detail",
        r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","state":"partially_filled","filledSize":"5"}}"#,
    );
    assert!(
        failure(&h).is_some(),
        "a fifth fill read live stops the edit"
    );
    assert!(
        !h.pending
            .iter()
            .any(|r| r.url.contains("batch-orders") || r.url.contains("order-detail")),
        "no replacement and no further read: {:?}",
        h.pending.iter().map(|r| &r.url).collect::<Vec<_>>()
    );
}
