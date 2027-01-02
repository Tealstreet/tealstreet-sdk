//! A private message names only what is attached to an order, so an order only it has named may
//! still hold a stop loss or take profit. An edit cancels and places again without them, so it
//! reads such an order first. Not known is never "none".
mod support;
use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::{Action, Command, Event, Method, Notice, Outcome, SocketId, VenueError};
use support::managed::*;

const UNREAD: &str = "Backpack hasn’t confirmed yet whether this order has a stop loss or take profit, so it wasn’t changed. Try again in a moment.";
const ATTACHED: &str = "Backpack cannot safely amend native attached TP/SL or related orders. Edit this order on Backpack.";

fn order_event(id: &str, extra: &str) -> String {
    format!(
        r#"{{"e":"orderAccepted","i":"{id}","E":2000000,"X":"New","s":"SOL_USDC_PERP","o":"Limit","S":"Bid","p":"140","q":"5","z":"0","f":"GTC"{extra}}}"#
    )
}

/// An account whose order list was read empty before the stream named order 123.
fn streamed() -> (Driver, SocketId) {
    let (mut e, socket) = ready();
    e.handle(1000.0, Event::WsOpened { socket });
    safe_cex_engine::test_support::prepared_actions(&mut e, 1000.0);
    ws(
        &mut e,
        socket,
        "account.orderUpdate",
        &order_event("123", ""),
    );
    e.drain_actions().for_each(drop);
    (e, socket)
}

fn amend(e: &mut Driver, command: u32, id: &str) {
    e.handle(
        2000.0,
        Event::Command(Command::AmendOrder {
            command,
            id: id.into(),
            price: Some(142.0),
            amount: None,
        }),
    );
}

fn failed(e: &mut Driver, command: u32) -> VenueError {
    let out: Vec<Action> = safe_cex_engine::test_support::prepared_actions(e, 2000.0);
    assert!(!out.iter().any(|action| matches!(action, Action::Http(_))));
    out.into_iter()
        .find_map(|action| match action {
            Action::Notice(Notice::CommandFailed {
                command: own,
                error,
            }) if own == command => Some(error),
            _ => None,
        })
        .expect("refused")
}

fn refused(e: &mut Driver, command: u32, message: &str) {
    let error = failed(e, command);
    assert_eq!(
        (error.message.as_str(), error.outcome),
        (message, Some(Outcome::NotSent))
    );
    let order = e.store().order("123").unwrap();
    assert_eq!((order.status, order.price), (OrderStatus::Open, 140.0));
}

fn row() -> serde_json::Value {
    serde_json::from_str(ORDER).unwrap()
}

const CANCELLED: &str = r#"{"id":"123","status":"Cancelled","executedQuantity":"0"}"#;

#[test]
fn an_order_only_the_stream_named_is_read_and_then_moved() {
    let (mut e, socket) = streamed();
    amend(&mut e, 1, "123");
    let read = requests(&mut e).pop().unwrap();
    assert_eq!((read.method, read.timeout_ms), (Method::Get, Some(2_000)));
    assert!(read.url.contains("/api/v1/order?"), "{}", read.url);
    assert!(read.url.contains("orderId=123"), "{}", read.url);
    reply(&mut e, &read, 200, ORDER);
    let cancel = requests(&mut e).pop().unwrap();
    assert_eq!(cancel.method, Method::Delete);
    reply(&mut e, &cancel, 200, CANCELLED);
    let place = requests(&mut e).pop().unwrap();
    assert!(
        place
            .body
            .as_deref()
            .unwrap()
            .contains(r#""price":"142.00""#)
    );
    reply(&mut e, &place, 200, r#"{"id":"124"}"#);
    let out: Vec<Action> = e.drain_actions().collect();
    assert!(out.iter().any(|action| matches!(
        action,
        Action::Notice(Notice::CommandDone { command: 1, result }) if result == r#"["124"]"#
    )));

    // Our own placement: nothing was attached to it, so its edit needs no read.
    ws(
        &mut e,
        socket,
        "account.orderUpdate",
        &order_event("124", ""),
    );
    e.drain_actions().for_each(drop);
    amend(&mut e, 2, "124");
    assert_eq!(requests(&mut e).pop().unwrap().method, Method::Delete);
}

#[test]
fn an_order_the_list_showed_needs_no_read() {
    let (mut e, _) = ready_orders(&format!("[{ORDER}]"));
    e.drain_actions().for_each(drop);
    amend(&mut e, 1, "123");
    assert_eq!(requests(&mut e).pop().unwrap().method, Method::Delete);
}

#[test]
fn a_stop_the_read_finds_refuses_this_edit_and_the_next() {
    for field in ["stopLossTriggerPrice", "takeProfitTriggerPrice"] {
        let (mut e, _) = streamed();
        amend(&mut e, 1, "123");
        let mut row = row();
        row[field] = "130".into();
        answer_order_read(&mut e, &row);
        refused(&mut e, 1, ATTACHED);
        amend(&mut e, 2, "123");
        refused(&mut e, 2, ATTACHED);
    }
}

#[test]
fn a_read_that_proves_nothing_changes_nothing_and_is_asked_again() {
    let mut other = row();
    other["id"] = "999".into();
    for (status, body) in [
        (503, String::new()),
        (408, String::new()),
        (429, String::new()),
        (
            404,
            r#"{"code":"RESOURCE_NOT_FOUND","message":"Not Found"}"#.into(),
        ),
        (200, "{}".into()),
        (200, "null".into()),
        (200, other.to_string()),
    ] {
        let (mut e, _) = streamed();
        amend(&mut e, 1, "123");
        let read = requests(&mut e).pop().unwrap();
        reply(&mut e, &read, status, &body);
        refused(&mut e, 1, UNREAD);
        amend(&mut e, 2, "123");
        answer_order_read(&mut e, &row());
        assert_eq!(requests(&mut e).pop().unwrap().method, Method::Delete);
    }
    let (mut e, _) = streamed();
    amend(&mut e, 1, "123");
    let read = requests(&mut e).pop().unwrap();
    e.handle(
        2000.0,
        Event::HttpFailed {
            request: read.id,
            error: "timed out",
        },
    );
    refused(&mut e, 1, UNREAD);
}

#[test]
fn a_stop_the_stream_names_while_the_read_is_out_refuses_the_edit() {
    let (mut e, socket) = streamed();
    amend(&mut e, 1, "123");
    let read = requests(&mut e).pop().unwrap();
    ws(
        &mut e,
        socket,
        "account.orderUpdate",
        &order_event("123", r#","b":"130""#),
    );
    e.drain_actions().for_each(drop);
    reply(&mut e, &read, 200, ORDER);
    refused(&mut e, 1, ATTACHED);
}
