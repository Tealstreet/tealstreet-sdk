//! A TP/SL attached inline to its entry has the entry as its native cancel target.
//! Cancelling only the leg must never cancel the entry: it is refused unsent, while a
//! leg named with its entry still rides the entry's one cancel. Beside other orders the leg
//! stays, the others go, and the command names every order that stayed (TEAL-1169).
#[allow(dead_code)]
mod support;
use safe_cex_engine::model::{OrderStatus, OrderType};
use safe_cex_engine::{Action, Command, Event, Method, Outcome};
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

/// Entry 13 with its legs, beside a standalone stop 91 and two waiting triggers.
fn beside_others(ids: &[&str]) -> Harness {
    let mut h = Harness::new();
    attached(&mut h);
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[
        {"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slOrderPrice":"-1","state":"live"}
    ]}"#);
    for id in ["501", "502"] {
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","algoId":"{id}","orderType":"trigger","side":"buy","marginMode":"cross","positionSide":"net","size":"4","orderPrice":"-1","triggerPrice":"61000","triggerPriceType":"last","state":"live"}}]}}"#
        ));
    }
    h.requests.clear();
    cancel(&mut h, ids);
    h
}

fn pause(h: &mut Harness, millis: u32) {
    let at = h.now + f64::from(millis);
    let timer = h
        .actions
        .iter()
        .rev()
        .find_map(|action| match action {
            Action::SetTimer { timer, at_ms } if *at_ms == at => Some(*timer),
            _ => None,
        })
        .expect("the next cancel is scheduled");
    h.handle(at, Event::TimerFired { timer });
    h.collect();
}

fn status(h: &Harness, id: &str) -> Option<OrderStatus> {
    h.e.store().order(id).map(|o| o.status)
}

const STOP_GONE: &str = r#"{"code":"0","data":[{"tpslId":"91","code":"0","msg":"success"}]}"#;

#[test]
fn a_leg_that_cannot_go_alone_does_not_hold_back_the_other_cancels() {
    let mut h = beside_others(&["13__stop_loss", "91__stop_loss", "13__take_profit"]);
    h.reply("cancel-tpsl", STOP_GONE);
    assert_eq!(writes(&h).len(), 1, "{:?}", writes(&h));
    let failure = h.failures.last().expect("the legs that stayed are named");
    for part in [
        "Order 13__stop_loss is attached to order 13",
        "Order 13__take_profit is attached to order 13",
        "The cancel of 2 of your BTCUSDT orders was not sent",
    ] {
        assert!(failure.message.contains(part), "{}", failure.message);
    }
    assert_eq!(failure.outcome, None);
    assert_eq!(status(&h, "91__stop_loss"), Some(OrderStatus::Canceled));
    all_open(&h);
}

#[test]
fn a_refused_cancel_does_not_stop_the_next_and_every_order_that_stayed_is_named() {
    let row = r#"{"code":"0","data":{"algoId":"501","code":"102014","msg":"busy"}}"#;
    let whole = r#"{"code":"102014","msg":"busy","data":null}"#;
    for refusal in [row, whole] {
        let mut h = beside_others(&["13__stop_loss", "501", "502"]);
        h.reply("cancel-algo", refusal);
        pause(&mut h, 350);
        h.reply(
            "cancel-algo",
            r#"{"code":"0","data":{"algoId":"502","code":"0","msg":"success"}}"#,
        );
        assert_eq!(writes(&h).len(), 2, "{:?}", writes(&h));
        let failure = h.failures.last().expect("the cancel failed");
        for part in [
            "Order 13__stop_loss is attached",
            "The cancel of your BTCUSDT order was refused, so it may still be open",
            "busy",
        ] {
            assert_eq!(
                failure.message.matches(part).count(),
                1,
                "{}",
                failure.message
            );
        }
        assert!(!failure.message.contains("other orders were cancelled"));
        assert_eq!(failure.outcome, None);
        assert_eq!(status(&h, "501"), Some(OrderStatus::Open));
        assert_eq!(status(&h, "502"), Some(OrderStatus::Canceled));
        all_open(&h);
    }
}

#[test]
fn an_unanswered_cancel_still_stops_the_rest_and_names_the_legs() {
    let mut h = beside_others(&["13__stop_loss", "501", "502"]);
    let request = h.take("cancel-algo");
    h.respond_status(request, 503, "unavailable");
    assert_eq!(writes(&h).len(), 1, "{:?}", writes(&h));
    let failure = h.failures.last().expect("the cancel failed");
    assert_eq!(failure.outcome, Some(Outcome::Unknown));
    assert_eq!(
        failure.message,
        "The cancel of 2 of your BTCUSDT orders was not sent, so they may still be open: The exchange didn’t confirm an earlier cancel. We couldn’t confirm the cancel of your BTCUSDT order, so it may still be open. Check your open orders and fills before trying again."
    );
    all_open(&h);
}

#[test]
fn a_dropped_leg_does_not_hold_back_the_others_either() {
    let mut h = Harness::new();
    attached(&mut h);
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[
        {"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slOrderPrice":"-1","state":"live"}
    ]}"#);
    let stop = h.e.store().order("91__stop_loss").unwrap().clone();
    h.e.store_mut().set_orders(vec![stop]);
    assert!(h.e.store().lost_order("13__stop_loss").is_some());
    h.requests.clear();
    cancel(&mut h, &["13__stop_loss", "91__stop_loss"]);
    h.reply("cancel-tpsl", STOP_GONE);
    let failure = h.failures.last().expect("the leg that stayed is named");
    assert!(
        (failure.message).contains("Order 13__stop_loss isn’t among your open orders"),
        "{}",
        failure.message
    );
}
