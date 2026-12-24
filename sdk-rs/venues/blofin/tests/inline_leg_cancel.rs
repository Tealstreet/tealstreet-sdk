//! A TP/SL attached inline to its entry has the entry as its native cancel target.
//! Cancelling only the leg must never cancel the entry: it is refused unsent, while a
//! leg named with its entry still rides the entry's one cancel.
#[allow(dead_code)]
mod support;
use safe_cex_engine::model::{OrderStatus, OrderType};
use safe_cex_engine::{Command, Event, Method, Outcome};
use support::*;

/// A limit entry carrying both attached legs, from the open-orders census.
fn attached(h: &mut Harness) {
    h.open_private();
    h.modes();
    h.reply(
        "account/positions",
        &format!("{{\"code\":\"0\",\"data\":[{POSITION}]}}"),
    );
    h.reply(
        "balances",
        r#"{"code":"0","data":[{"currency":"USDT","balance":"1010","available":"1000","frozen":"10"}]}"#,
    );
    h.reply("orders-pending", r#"{"code":"0","data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"13","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1"}]}"#);
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    for path in ["orders-tpsl-pending", "orders-algo-pending"] {
        h.reply(path, r#"{"code":"0","data":[]}"#);
    }
    assert_eq!(
        h.e.store().order("13__take_profit").map(|o| o.kind),
        Some(OrderType::TakeProfit)
    );
}

fn cancel(h: &mut Harness, ids: &[&str]) {
    h.handle(
        h.now + 1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: ids.iter().map(|id| (*id).into()).collect(),
        }),
    );
    h.collect();
}

fn writes(h: &Harness) -> Vec<&String> {
    h.requests
        .iter()
        .filter(|(method, _)| *method == Method::Post)
        .map(|(_, url)| url)
        .collect()
}

fn all_open(h: &Harness) {
    for id in ["13", "13__take_profit", "13__stop_loss"] {
        assert_eq!(
            h.e.store().order(id).unwrap().status,
            OrderStatus::Open,
            "{id}"
        );
    }
}

#[test]
fn a_lone_inline_leg_cancel_is_refused_and_never_cancels_its_entry() {
    for ids in [
        &["13__take_profit"][..],
        &["13__stop_loss"],
        &["13__take_profit", "13__stop_loss"],
    ] {
        let mut h = Harness::new();
        attached(&mut h);
        cancel(&mut h, ids);
        assert!(writes(&h).is_empty(), "{ids:?}: {:?}", writes(&h));
        let failure = h.failures.last().expect("the cancel was refused");
        assert_eq!(failure.outcome, Some(Outcome::NotSent), "{ids:?}");
        assert!(
            failure.message.contains("wasn’t cancelled"),
            "{}",
            failure.message
        );
        all_open(&h);
    }
}

#[test]
fn an_inline_leg_named_with_its_entry_rides_the_entrys_single_cancel() {
    let mut h = Harness::new();
    attached(&mut h);
    cancel(&mut h, &["13__take_profit", "13"]);
    let r = h.take("cancel-batch-orders");
    let body: serde_json::Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
    assert_eq!(
        body,
        serde_json::json!([{"instId":"BTC-USDT","orderId":"13"}])
    );
    assert_eq!(writes(&h).len(), 1, "{:?}", writes(&h));
    assert!(h.failures.is_empty(), "{:?}", h.failures);
}
