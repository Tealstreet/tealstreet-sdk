//! MEXC documents one stop order with `stopLossPrice` and `takeProfitPrice`, and `triggerSide`
//! 0 until one of them triggers (`stoporder/list/orders`). Both show, and nothing ends one of
//! them unsaid (TEAL-1549).
use super::*;
use safe_cex_engine::model::{Order, OrderStatus, OrderType};
use safe_cex_engine::{HttpRequest, Method, Outcome, SocketId};

const SL: &str = "9__stop_loss";
const TP: &str = "9__take_profit";

/// The documented answer's fields, as one waiting order of a long position.
fn stop_order(stop_loss: f64, take_profit: f64, state: u8, trigger_side: u8) -> String {
    format!(
        r#"{{"id":9,"orderId":0,"symbol":"BTC_USDT","positionId":"pos","stopLossPrice":{stop_loss},"takeProfitPrice":{take_profit},"state":{state},"triggerSide":{trigger_side},"positionType":1,"vol":60,"realityVol":0,"placeOrderId":0,"errorCode":0,"version":1,"isFinished":0,"lossTrend":1,"profitTrend":1}}"#
    )
}

fn push(e: &mut TestEngine, private: SocketId, channel: &str, row: &str) {
    ws(
        e,
        private,
        &format!(r#"{{"channel":"push.personal.{channel}","data":{row}}}"#),
    );
    e.drain_actions().for_each(drop);
}

/// A long position of 60 with one order holding a stop at 55000 and a take profit at 65000.
fn pair() -> (TestEngine, SocketId) {
    let (mut e, private, _) = guarded_fixture();
    push(
        &mut e,
        private,
        "stop.order",
        &stop_order(55000., 65000., 1, 0),
    );
    (e, private)
}

fn open(e: &TestEngine, id: &str) -> Option<Order> {
    (e.store().order(id).cloned()).filter(|order| order.status == OrderStatus::Open)
}

fn cancel(e: &mut TestEngine, command: u32, ids: &[&str]) {
    e.handle(
        300.,
        Event::Command(Command::CancelOrders {
            command,
            ids: ids.iter().map(|id| (*id).into()).collect(),
        }),
    );
}

fn refused(e: &mut TestEngine) -> safe_cex_engine::VenueError {
    let actions = drained(e);
    assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
    let error = (actions.into_iter())
        .find_map(|action| match action {
            Action::Notice(Notice::CommandFailed { error, .. }) => Some(error),
            _ => None,
        })
        .expect("refused");
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    error
}

fn body(request: &HttpRequest) -> serde_json::Value {
    serde_json::from_str(request.body.as_deref().unwrap()).unwrap()
}

fn shows_both(e: &TestEngine) {
    let stop = open(e, SL).expect("the stop");
    let take = open(e, TP).expect("the take profit");
    assert_eq!((stop.kind, stop.price), (OrderType::StopLoss, 55000.));
    assert_eq!((take.kind, take.price), (OrderType::TakeProfit, 65000.));
    for row in [stop, take] {
        assert_eq!(row.parent_id.as_deref(), Some("9"));
        assert!(row.reduce_only);
        assert_eq!(row.side, safe_cex_engine::model::OrderSide::Sell);
    }
    assert!(e.store().order("9").is_none(), "no third row");
}

#[test]
fn an_order_with_both_prices_shows_its_stop_and_its_take_profit() {
    let (e, _) = pair();
    shows_both(&e);

    // The same from the list MEXC is asked for at the start.
    let (mut e, _, reads, _) = private_started();
    let list = format!(
        r#"{{"success":true,"code":0,"data":[{}]}}"#,
        stop_order(55000., 65000., 1, 0)
    );
    for read in reads {
        let stops = read.url.contains("/stoporder/list/orders");
        let empty = r#"{"success":true,"code":0,"data":[]}"#;
        response(&mut e, &read, if stops { &list } else { empty });
    }
    shows_both(&e);
}

#[test]
fn an_order_with_one_price_keeps_its_own_id_and_kind() {
    for (stop_loss, take_profit, kind, price) in [
        (55000., 0., OrderType::StopLoss, 55000.),
        (0., 65000., OrderType::TakeProfit, 65000.),
    ] {
        let (mut e, private, _) = guarded_fixture();
        push(
            &mut e,
            private,
            "stop.order",
            &stop_order(stop_loss, take_profit, 1, 0),
        );
        let row = open(&e, "9").unwrap();
        assert_eq!((row.kind, row.price, row.parent_id), (kind, price, None));
        assert!(e.store().order(SL).is_none() && e.store().order(TP).is_none());
        cancel(&mut e, 1, &["9"]);
        let sent = requests(&mut e).remove(0);
        assert_eq!(body(&sent), serde_json::json!([{"stopPlanOrderId":"9"}]));
    }
}

#[test]
fn a_side_removed_or_added_on_mexc_changes_the_rows() {
    let (mut e, private) = pair();
    push(&mut e, private, "stop.order", &stop_order(55000., 0., 1, 0));
    assert_eq!(open(&e, "9").unwrap().kind, OrderType::StopLoss);
    assert!(open(&e, SL).is_none() && open(&e, TP).is_none());
    push(
        &mut e,
        private,
        "stop.order",
        &stop_order(55000., 65000., 1, 0),
    );
    shows_both(&e);
}

#[test]
fn a_triggered_order_ends_both_sides() {
    for (trigger_side, closed, canceled) in [(1, TP, SL), (2, SL, TP)] {
        let (mut e, private) = pair();
        push(
            &mut e,
            private,
            "stop.order",
            &stop_order(55000., 65000., 3, trigger_side),
        );
        let status = |id: &str| e.store().order(id).map(|order| order.status);
        assert!(matches!(status(closed), None | Some(OrderStatus::Closed)));
        assert!(matches!(
            status(canceled),
            None | Some(OrderStatus::Canceled)
        ));
        // A late copy of the waiting order brings neither back.
        push(
            &mut e,
            private,
            "stop.order",
            &stop_order(55000., 65000., 1, 0),
        );
        assert!(open(&e, SL).is_none() && open(&e, TP).is_none());
        push(&mut e, private, "stop.order", &stop_order(0., 65000., 1, 0));
        assert!(open(&e, "9").is_none());
    }
}

#[test]
fn a_message_that_ends_the_order_without_its_prices_ends_both() {
    let (mut e, private) = pair();
    push(&mut e, private, "stop.order", &stop_order(0., 0., 2, 0));
    assert!(open(&e, SL).is_none() && open(&e, TP).is_none() && open(&e, "9").is_none());
}

#[test]
fn a_cancel_of_one_side_says_so_and_sends_nothing() {
    for (id, other) in [(SL, "take profit at 65000"), (TP, "stop loss at 55000")] {
        let (mut e, _) = pair();
        cancel(&mut e, 1, &[id]);
        let error = refused(&mut e);
        assert_eq!(
            error.message,
            format!(
                "This order was not cancelled. MEXC keeps it in one order with your {other}, and cancelling one cancels both. To cancel both, cancel them together or use Cancel all, which cancels every order on this coin"
            )
        );
        shows_both(&e);

        // The trader's own "cancel anyway" ends the order, and both rows with it.
        e.handle(
            400.,
            Event::Command(Command::CancelOrdersWithoutStop {
                command: 2,
                ids: vec![id.into()],
            }),
        );
        let sent = requests(&mut e).remove(0);
        assert!(sent.url.ends_with("/stoporder/cancel"));
        assert_eq!(body(&sent), serde_json::json!([{"stopPlanOrderId":"9"}]));
        reply(&mut e, &sent, 450., r#"{"success":true,"code":0}"#);
        assert!(open(&e, SL).is_none() && open(&e, TP).is_none());
    }
}

/// "Cancel anyway" ends every pair, so each other side is named, and that nothing was cancelled.
#[test]
fn a_cancel_of_one_side_of_two_orders_names_both_others() {
    let (mut e, private) = pair();
    let second = stop_order(50000., 70000., 1, 0).replace(r#""id":9"#, r#""id":8"#);
    push(&mut e, private, "stop.order", &second);
    cancel(&mut e, 1, &[TP, "8__take_profit"]);
    assert_eq!(
        refused(&mut e).message,
        "None of these 2 orders was cancelled. MEXC keeps some of them in one order with another that you did not select: your BTCUSDT stop loss at 55000, your BTCUSDT stop loss at 50000, and cancelling one cancels both. Select those too, or use Cancel all, which cancels every order on a coin"
    );
    cancel(&mut e, 2, &[TP, "8__take_profit", "8__stop_loss"]);
    assert_eq!(
        refused(&mut e).message,
        "None of these 3 orders was cancelled. MEXC keeps one of them in one order with another that you did not select: your BTCUSDT stop loss at 55000, and cancelling one cancels both. Select those too, or use Cancel all, which cancels every order on a coin"
    );
    shows_both(&e);
}

#[test]
fn a_cancel_of_both_is_one_request_for_the_one_order() {
    let (mut e, _) = pair();
    cancel(&mut e, 1, &[SL, TP]);
    let mut sent = requests(&mut e);
    assert_eq!(sent.len(), 1);
    let sent = sent.remove(0);
    assert_eq!(body(&sent), serde_json::json!([{"stopPlanOrderId":"9"}]));
    reply(&mut e, &sent, 350., r#"{"success":true,"code":0}"#);
    assert!(open(&e, SL).is_none() && open(&e, TP).is_none());
    assert!(requests(&mut e).iter().all(|r| r.method == Method::Get));
}

#[test]
fn cancel_all_ends_both() {
    let (mut e, _) = pair();
    e.handle(
        300.,
        Event::Command(Command::CancelSymbolOrders {
            command: 1,
            symbol: "BTCUSDT".into(),
        }),
    );
    let mut now = 300.;
    for path in [
        "/order/cancel_all",
        "/planorder/cancel_all",
        "/stoporder/cancel_all",
    ] {
        let sent = requests(&mut e).remove(0);
        assert!(sent.url.ends_with(path), "{}", sent.url);
        now += 10.;
        reply(&mut e, &sent, now, r#"{"success":true,"code":0}"#);
    }
    assert!(open(&e, SL).is_none() && open(&e, TP).is_none());
}

#[test]
fn moving_one_price_sends_the_other_unchanged() {
    for (id, price, stop_loss, take_profit) in [
        (SL, 53000., "53000", "65000"),
        (TP, 66000., "55000", "66000"),
    ] {
        let (mut e, private, _) = guarded_fixture();
        let row = exact_stop_row()
            .replace("\"id\":\"guarded\"", "\"id\":\"9\"")
            .replace("\"triggerSide\":2", "\"triggerSide\":0")
            .replace("\"takeProfitPrice\":0", "\"takeProfitPrice\":65000");
        push(&mut e, private, "stop.order", &row);
        e.handle(
            300.,
            Event::Command(Command::AmendOrder {
                command: 1,
                id: id.into(),
                price: Some(price),
                amount: None,
            }),
        );
        let inspect = requests(&mut e).remove(0);
        assert!(inspect.url.contains("/stoporder/list/orders"));
        inspect_reply(&mut e, &inspect, 310., &row);
        let edit = requests(&mut e).remove(0);
        assert!(edit.url.ends_with("/stoporder/change_plan_price"));
        let sent = body(&edit);
        assert_eq!(sent["stopPlanOrderId"], "9");
        assert_eq!(sent["stopLossPrice"], stop_loss);
        assert_eq!(sent["takeProfitPrice"], take_profit);
        reply(&mut e, &edit, 350., r#"{"success":true,"code":0}"#);
        assert_eq!(open(&e, id).unwrap().price, price);
        let other = if id == SL { (TP, 65000.) } else { (SL, 55000.) };
        assert_eq!(open(&e, other.0).unwrap().price, other.1);
    }
}

#[test]
fn a_new_size_for_one_side_is_refused_rather_than_risk_both() {
    let (mut e, _) = pair();
    e.handle(
        300.,
        Event::Command(Command::AmendOrder {
            command: 1,
            id: SL.into(),
            price: None,
            amount: Some(20.),
        }),
    );
    assert!(refused(&mut e).message.contains("in one order"));
    shows_both(&e);
}

const ENTRY: &str = r#"{"orderId":"one","symbol":"BTC_USDT","side":1,"orderType":1,"vol":60,"dealVol":0,"price":59000,"state":2}"#;
const UNREAD: &str = "MEXC hasn’t confirmed this order’s stop loss and take profit yet, so it wasn’t changed. Try again in a moment.";

fn amend_entry(e: &mut TestEngine, now: f64) {
    e.handle(
        now,
        Event::Command(Command::AmendOrder {
            command: 1,
            id: "one".into(),
            price: Some(58000.),
            amount: None,
        }),
    );
}

#[test]
fn a_waiting_entry_is_checked_against_the_list_before_its_cancel() {
    // Nothing attached: the edit goes on.
    let (mut e, private, _) = guarded_fixture();
    push(&mut e, private, "order", ENTRY);
    amend_entry(&mut e, 300.);
    let read = requests(&mut e).remove(0);
    assert_eq!((read.method, read.timeout_ms), (Method::Get, Some(2_000)));
    assert!(
        read.url
            .ends_with("/order/list/open_orders/BTC_USDT?page_num=1&page_size=100"),
        "{}",
        read.url
    );
    inspect_reply(&mut e, &read, 310., ENTRY);
    assert!(requests(&mut e).remove(0).url.ends_with("/order/cancel"));

    // A stop nobody had named: nothing is cancelled, and the next try knows it.
    let (mut e, private, _) = guarded_fixture();
    push(&mut e, private, "order", ENTRY);
    amend_entry(&mut e, 300.);
    let read = requests(&mut e).remove(0);
    let with_stop = ENTRY.replace(
        "\"state\":2",
        "\"state\":2,\"stopLossPrice\":55000,\"takeProfitPrice\":0,\"lossTrend\":1",
    );
    inspect_reply(&mut e, &read, 310., &with_stop);
    assert!(refused(&mut e).message.contains("only now confirmed"));
    let entry = open(&e, "one").unwrap();
    assert_eq!((entry.price, entry.stop_loss), (59000., Some(55000.)));
}

#[test]
fn a_waiting_entry_the_list_cannot_settle_stays_as_it_is() {
    for answer in [
        r#"{"success":true,"code":0,"data":[]}"#,
        r#"{"success":false,"code":500,"message":"busy"}"#,
        "{}",
    ] {
        let (mut e, private, _) = guarded_fixture();
        push(&mut e, private, "order", ENTRY);
        amend_entry(&mut e, 300.);
        let read = requests(&mut e).remove(0);
        reply(&mut e, &read, 310., answer);
        assert_eq!(refused(&mut e).message, UNREAD);
        assert_eq!(open(&e, "one").unwrap().price, 59000.);
    }
    let (mut e, private, _) = guarded_fixture();
    push(&mut e, private, "order", ENTRY);
    amend_entry(&mut e, 300.);
    let read = requests(&mut e).remove(0);
    e.handle(
        2_400.,
        Event::HttpFailed {
            request: read.id,
            error: "timed out",
        },
    );
    assert_eq!(refused(&mut e).message, UNREAD);
}

/// A full page may leave the entry to the next one.
#[test]
fn a_waiting_entry_past_the_first_page_is_found() {
    let others: Vec<_> = (0..100)
        .map(|n| ENTRY.replace("\"one\"", &format!("\"other{n}\"")))
        .collect();
    let full = others.join(",");
    let (mut e, private, _) = guarded_fixture();
    push(&mut e, private, "order", ENTRY);
    amend_entry(&mut e, 300.);
    let first = requests(&mut e).remove(0);
    inspect_reply(&mut e, &first, 310., &full);
    let second = requests(&mut e).remove(0);
    assert!(
        second.url.ends_with("page_num=2&page_size=100"),
        "{}",
        second.url
    );
    assert_eq!(second.timeout_ms, Some(2_000));
    inspect_reply(&mut e, &second, 320., ENTRY);
    assert!(requests(&mut e).remove(0).url.ends_with("/order/cancel"));

    // It is never read without end.
    let (mut e, private, _) = guarded_fixture();
    push(&mut e, private, "order", ENTRY);
    amend_entry(&mut e, 300.);
    for page in 1..=5 {
        let read = requests(&mut e).remove(0);
        assert!(
            read.url.contains(&format!("page_num={page}&")),
            "{}",
            read.url
        );
        inspect_reply(&mut e, &read, 310. + f64::from(page), &full);
    }
    assert_eq!(refused(&mut e).message, UNREAD);
}

/// MEXC sends 0 for a side an order does not have, so one left out was not removed.
#[test]
fn a_message_that_leaves_a_side_out_keeps_it() {
    let without = |row: String, field: &str| {
        let mut row: serde_json::Value = serde_json::from_str(&row).unwrap();
        row.as_object_mut().unwrap().remove(field).unwrap();
        row
    };
    for field in ["stopLossPrice", "takeProfitPrice"] {
        let (mut e, private) = pair();
        let mut row = without(stop_order(55000., 65000., 1, 0), field);
        push(&mut e, private, "stop.order", &row.to_string());
        shows_both(&e);
        row.as_object_mut()
            .unwrap()
            .remove(if field == "stopLossPrice" {
                "takeProfitPrice"
            } else {
                "stopLossPrice"
            });
        push(&mut e, private, "stop.order", &row.to_string());
        shows_both(&e);
        // The one it does name still moves.
        let moved = without(stop_order(54000., 66000., 1, 0), field);
        push(&mut e, private, "stop.order", &moved.to_string());
        let prices = [SL, TP].map(|id| open(&e, id).unwrap().price);
        let expected = if field == "stopLossPrice" {
            [55000., 66000.]
        } else {
            [54000., 65000.]
        };
        assert_eq!(prices, expected);
        // Its end still ends both.
        let ended = without(stop_order(55000., 65000., 2, 0), field);
        push(&mut e, private, "stop.order", &ended.to_string());
        assert!(open(&e, SL).is_none() && open(&e, TP).is_none() && open(&e, "9").is_none());
    }
    // Sides with sizes of their own keep them too.
    let (mut e, private, _) = guarded_fixture();
    let sized = stop_order(55000., 65000., 1, 0).replace(
        "\"vol\":60",
        "\"vol\":60,\"stopLossVol\":60,\"takeProfitVol\":20",
    );
    push(&mut e, private, "stop.order", &sized);
    let before = open(&e, TP).unwrap().amount;
    let mut row = without(sized, "takeProfitPrice");
    row.as_object_mut().unwrap().remove("takeProfitVol");
    push(&mut e, private, "stop.order", &row.to_string());
    assert_eq!(open(&e, TP).unwrap().amount, before);
    assert!(before < open(&e, SL).unwrap().amount);

    // One price alone keeps its kind.
    let (mut e, private, _) = guarded_fixture();
    push(&mut e, private, "stop.order", &stop_order(0., 65000., 1, 0));
    let mut row = without(stop_order(0., 65000., 1, 0), "takeProfitPrice");
    row.as_object_mut().unwrap().remove("stopLossPrice");
    push(&mut e, private, "stop.order", &row.to_string());
    let only = open(&e, "9").unwrap();
    assert_eq!((only.kind, only.price), (OrderType::TakeProfit, 65000.));
}
