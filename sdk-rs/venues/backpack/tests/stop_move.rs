//! A stop moves by placing the new one first (TEAL-1158): Backpack rests two reduce-only stops for
//! one position side by side, and removes one left behind once the position closes.
mod support;
use safe_cex_engine::model::OrderType;
use safe_cex_engine::{Action, Command, Event, HttpRequest, Method, Notice, Outcome, VenueError};
use support::managed::*;

/// A reduce-only sell stop at 130 guarding the fixture's long of 5, the market at 140.
fn resting(kind: &str) -> Driver {
    let trigger = if kind == "stop" { "130" } else { "150" };
    let order = ORDER
        .replace(
            "\"orderType\":\"Limit\"",
            &format!(
                "\"orderType\":\"Market\",\"triggerPrice\":\"{trigger}\",\"triggerQuantity\":\"5\",\"reduceOnly\":true"
            ),
        )
        .replace("\"side\":\"Bid\"", "\"side\":\"Ask\"");
    let (mut e, _) = ready_orders(&format!("[{order}]"));
    e.drain_actions().for_each(drop);
    e.store_mut().update_ticker(SYMBOL, |t| {
        t.last = 140.0;
        t.mark = 140.0;
        t.index = 140.0;
    });
    let expected = if kind == "stop" {
        OrderType::StopLoss
    } else {
        OrderType::TakeProfit
    };
    assert_eq!(e.store().order("123").unwrap().kind, expected);
    e
}

fn amend(e: &mut Driver, price: f64) -> HttpRequest {
    e.handle(
        2000.0,
        Event::Command(Command::AmendOrder {
            command: 1,
            id: "123".into(),
            price: Some(price),
            amount: None,
        }),
    );
    let mut sent = requests(e);
    assert_eq!(sent.len(), 1, "one write at a time");
    sent.pop().unwrap()
}

fn json(request: &HttpRequest) -> serde_json::Value {
    serde_json::from_str(request.body.as_deref().unwrap()).unwrap()
}

/// The new stop, placed before anything is cancelled, with our client ID.
fn new_stop(e: &mut Driver) -> (HttpRequest, u64) {
    let place = amend(e, 125.0);
    assert_eq!(place.method, Method::Post);
    assert!(place.url.ends_with("/api/v1/order"), "{}", place.url);
    let body = json(&place);
    assert_eq!(body["triggerPrice"], "125.00");
    assert_eq!(body["triggerQuantity"], "5.00");
    assert_eq!(body["reduceOnly"], true);
    assert_eq!(body["triggerBy"], "MarkPrice");
    let client = body["clientId"].as_u64().expect("our client ID");
    (place, client)
}

fn ended(out: &[Action]) -> Result<String, VenueError> {
    out.iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandDone { command: 1, result }) => Some(Ok(result.clone())),
            Action::Notice(Notice::CommandFailed { command: 1, error }) => Some(Err(error.clone())),
            _ => None,
        })
        .expect("the move ended")
}

fn writes(out: &[Action]) -> Vec<&HttpRequest> {
    out.iter()
        .filter_map(|a| match a {
            Action::Http(r) if r.method != Method::Get => Some(r),
            _ => None,
        })
        .collect()
}

/// The new stop was accepted: the old one is cancelled, and only then.
fn to_old_cancel(e: &mut Driver) -> HttpRequest {
    let (place, _) = new_stop(e);
    reply(e, &place, 200, r#"{"id":"456"}"#);
    let mut sent = requests(e);
    let cancel = sent.pop().expect("the old stop's cancel");
    assert!(sent.is_empty());
    assert_eq!(cancel.method, Method::Delete);
    assert_eq!(json(&cancel)["orderId"], "123");
    cancel
}

#[test]
fn the_new_stop_rests_before_the_old_one_is_cancelled() {
    let mut e = resting("stop");
    let cancel = to_old_cancel(&mut e);
    reply(
        &mut e,
        &cancel,
        200,
        r#"{"id":"123","status":"Cancelled","executedQuantity":"0"}"#,
    );
    let out = actions(&mut e);
    assert!(writes(&out).is_empty());
    assert_eq!(ended(&out).unwrap(), r#"["456"]"#);
}

#[test]
fn a_refused_new_stop_cancels_nothing_and_says_so() {
    let mut e = resting("stop");
    let (place, _) = new_stop(&mut e);
    reply(
        &mut e,
        &place,
        400,
        r#"{"code":"INVALID_ORDER","message":"Trigger price too close"}"#,
    );
    let out = actions(&mut e);
    assert!(
        out.iter().all(|a| !matches!(a, Action::Http(_))),
        "nothing cancelled or resent"
    );
    let error = ended(&out).unwrap_err();
    assert!(
        error.message.starts_with(
            "Your SOL_USDC_PERP stop was not moved, and the old stop at 130 is still in place."
        ),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("Trigger price too close"),
        "{}",
        error.message
    );
}

fn lookup(e: &mut Driver, place: &HttpRequest) -> HttpRequest {
    // A success status whose body names no order ID proves nothing either way.
    reply(e, place, 200, "{}");
    let mut sent = requests(e);
    let read = sent.pop().expect("the open-orders read");
    assert!(sent.is_empty());
    assert_eq!(read.method, Method::Get);
    assert!(read.url.contains("/api/v1/orders"), "{}", read.url);
    read
}

#[test]
fn an_unclear_answer_found_by_our_client_id_cancels_the_old_stop() {
    let mut e = resting("stop");
    let (place, client) = new_stop(&mut e);
    let read = lookup(&mut e, &place);
    let rows = format!(
        r#"[{{"id":"456","clientId":{client},"side":"Ask","triggerPrice":"125","triggerQuantity":"5"}}]"#
    );
    reply(&mut e, &read, 200, &rows);
    let mut sent = requests(&mut e);
    let cancel = sent.pop().expect("the old stop's cancel");
    assert!(sent.is_empty());
    assert_eq!(cancel.method, Method::Delete);
    assert_eq!(json(&cancel)["orderId"], "123");
    reply(
        &mut e,
        &cancel,
        200,
        r#"{"id":"123","status":"Cancelled","executedQuantity":"0"}"#,
    );
    assert_eq!(ended(&actions(&mut e)).unwrap(), r#"["456"]"#);
}

const BOTH_MAY_REST: &str = "Moving your SOL_USDC_PERP stop wasn’t confirmed. The old stop at 130 was kept, and the new one at 125 may still be open too. Check your open orders.";

#[test]
fn an_unclear_answer_not_found_cancels_nothing_and_names_both_prices() {
    let mut e = resting("stop");
    let (place, _) = new_stop(&mut e);
    let read = lookup(&mut e, &place);
    reply(&mut e, &read, 200, "[]");
    let out = actions(&mut e);
    assert!(writes(&out).is_empty(), "nothing cancelled or resent");
    let error = ended(&out).unwrap_err();
    assert_eq!(error.message, BOTH_MAY_REST);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
}

#[test]
fn an_unreadable_lookup_cancels_nothing_and_names_both_prices() {
    let mut e = resting("stop");
    let (place, _) = new_stop(&mut e);
    let read = lookup(&mut e, &place);
    reply(&mut e, &read, 200, "not json");
    let out = actions(&mut e);
    assert!(writes(&out).is_empty());
    assert_eq!(ended(&out).unwrap_err().message, BOTH_MAY_REST);
}

#[test]
fn a_new_stop_lost_in_transport_names_both_prices() {
    let mut e = resting("stop");
    let (place, _) = new_stop(&mut e);
    reply(&mut e, &place, 503, "unavailable");
    let out = actions(&mut e);
    assert!(writes(&out).is_empty(), "never resent");
    assert_eq!(ended(&out).unwrap_err().message, BOTH_MAY_REST);
}

#[test]
fn an_old_stop_that_cannot_be_cancelled_leaves_both_and_says_so() {
    let mut e = resting("stop");
    let cancel = to_old_cancel(&mut e);
    reply(
        &mut e,
        &cancel,
        400,
        r#"{"code":"INVALID_ORDER","message":"Order cannot be cancelled"}"#,
    );
    let out = actions(&mut e);
    assert!(writes(&out).is_empty(), "neither write is sent again");
    let error = ended(&out).unwrap_err();
    assert!(
        error.message.starts_with(
            "The new SOL_USDC_PERP stop at 125 is open, and the old one at 130 was not cancelled, so it may still be open too."
        ),
        "{}",
        error.message
    );
    assert!(
        error.legacy_text().contains("456"),
        "the new stop's ID is named"
    );
}

#[test]
fn an_old_stop_whose_cancel_is_lost_says_both_may_rest() {
    let mut e = resting("stop");
    let cancel = to_old_cancel(&mut e);
    reply(&mut e, &cancel, 503, "unavailable");
    let out = actions(&mut e);
    assert!(writes(&out).is_empty());
    assert_eq!(
        ended(&out).unwrap_err().message,
        "Moving your SOL_USDC_PERP stop wasn’t confirmed. The new stop at 125 is open, and the old one at 130 may still be open too. Check your open orders."
    );
}

const CLOSED: &str =
    "Your SOL_USDC_PERP position closed while its stop was moving, so its stops were removed.";

#[test]
fn a_position_closed_before_the_old_cancel_is_no_failed_move() {
    let mut e = resting("stop");
    let cancel = to_old_cancel(&mut e);
    // The old stop fired and closed the position, so its cancel finds nothing.
    e.store_mut().set_positions(vec![]);
    reply(
        &mut e,
        &cancel,
        400,
        r#"{"code":"RESOURCE_NOT_FOUND","message":"Order not found"}"#,
    );
    let out = actions(&mut e);
    assert!(writes(&out).is_empty());
    assert_eq!(ended(&out).unwrap_err().message, CLOSED);
}

#[test]
fn a_position_closed_before_the_new_stop_is_no_failed_move() {
    let mut e = resting("stop");
    let (place, _) = new_stop(&mut e);
    e.store_mut().set_positions(vec![]);
    reply(
        &mut e,
        &place,
        400,
        r#"{"code":"INVALID_ORDER","message":"Reduce only order not reduced"}"#,
    );
    let out = actions(&mut e);
    assert!(out.iter().all(|a| !matches!(a, Action::Http(_))));
    assert_eq!(ended(&out).unwrap_err().message, CLOSED);
}

#[test]
fn a_take_profit_still_cancels_first() {
    let mut e = resting("take profit");
    let first = amend(&mut e, 155.0);
    assert_eq!(
        first.method,
        Method::Delete,
        "take profits are not proven to rest side by side"
    );
}
