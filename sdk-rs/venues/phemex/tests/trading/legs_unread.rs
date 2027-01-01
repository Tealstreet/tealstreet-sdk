//! Phemex names an order's stop loss and take profit in every row, "0" for none. A row that
//! leaves them out says nothing, so an edit that cancels the order and places it again waits
//! until they are known: it would otherwise place it without them.
use super::*;

const UNREAD: &str = "Phemex hasn’t confirmed this order’s stop loss and take profit yet, so it wasn’t changed. Try again in a moment.";

/// A row that leaves both out.
fn unnamed() -> Value {
    let mut row = live_row("old");
    for field in ["stopLossRp", "takeProfitRp"] {
        row.as_object_mut().unwrap().remove(field).unwrap();
    }
    row
}

fn named(mut row: Value, stop: &str) -> Value {
    row["stopLossRp"] = json!(stop);
    row["takeProfitRp"] = json!("0");
    row["slTrigger"] = json!("ByLastPrice");
    row
}

fn resize(e: &mut Engine<PhemexPerpetuals>, command_id: u32) -> Vec<Action> {
    command(
        e,
        Command::AmendOrder {
            command: command_id,
            id: "old".into(),
            price: None,
            amount: Some(0.2),
        },
    )
}

fn refused(actions: &[Action]) {
    assert_eq!(done(actions).unwrap_err(), UNREAD);
    assert!(writes(actions).is_empty(), "{actions:?}");
    assert!(actions.iter().any(|action| matches!(
        action,
        Action::Notice(Notice::CommandFailed { error, .. })
            if error.outcome == Some(safe_cex_engine::Outcome::NotSent)
    )));
}

/// `ws_orders`, with what it makes the engine do.
fn push(e: &mut Engine<PhemexPerpetuals>, socket: SocketId, kind: &str, row: Value) -> Vec<Action> {
    let mut text = json!({"type":kind,"timestamp":2_000_000_000_u64,"orders_p":[row]});
    if kind == "snapshot" {
        text["sequence"] = json!(1);
    }
    e.handle(
        1002.,
        Event::WsMessage {
            socket,
            text: &text.to_string(),
        },
    );
    e.drain_actions().collect()
}

fn answer(e: &mut Engine<PhemexPerpetuals>, read: &HttpRequest, row: Value) {
    let body = json!({"code":0,"msg":"","data":{"rows":[row]}}).to_string();
    reply(e, 1100., read, 200, &body);
}

fn open_stop(e: &Engine<PhemexPerpetuals>) -> Option<f64> {
    let leg = e.store().order("old__stop_loss");
    let leg = leg.filter(|leg| leg.status == OrderStatus::Open);
    assert_eq!(
        leg.map(|leg| leg.price),
        e.store().order("old").unwrap().stop_loss
    );
    leg.map(|leg| leg.price)
}

/// Cancels the order, then places it again with this stop.
fn resized_with(e: &mut Engine<PhemexPerpetuals>, command_id: u32, stop: Option<&str>) {
    let cancel = writes(&resize(e, command_id)).remove(0);
    assert!(cancel.url.contains("/g-orders/cancel?"), "{}", cancel.url);
    let replaced = respond(
        e,
        &cancel,
        json!({"code":0,"data":{"orderID":"old","ordStatus":"Canceled","cumQtyRq":"0"}}),
    );
    let replacement = &writes(&replaced)[0];
    assert_eq!(p(replacement, "stopLossRp").as_deref(), stop);
    assert_eq!(p(replacement, "orderQtyRq").as_deref(), Some("0.2"));
}

#[test]
fn a_row_that_leaves_them_out_has_the_order_read_and_a_resize_waits_for_it() {
    let (mut e, socket) = authenticated("OneWay");
    let seen = push(&mut e, socket, "incremental", unnamed());
    let read = open_order_reads(&seen).pop().expect("the order is read");
    refused(&resize(&mut e, 1));
    assert_eq!(e.store().order("old").unwrap().status, OrderStatus::Open);
    answer(&mut e, &read, named(unnamed(), "68000"));
    assert_eq!(open_stop(&e), Some(68000.));
    resized_with(&mut e, 2, Some("68000"));
}

/// The stop was known: a later row without the fields, in a message or in the whole list of a new
/// connection, neither takes it away nor lets an edit go on without it.
#[test]
fn a_known_stop_outlives_a_row_that_leaves_it_out() {
    for reconnects in [false, true] {
        let (mut e, mut socket) = authenticated("OneWay");
        push(&mut e, socket, "snapshot", named(unnamed(), "68000"));
        assert_eq!(open_stop(&e), Some(68000.));
        let kind = if reconnects {
            socket = reconnected(&mut e, socket);
            "snapshot"
        } else {
            "incremental"
        };
        let seen = push(&mut e, socket, kind, unnamed());
        assert_eq!(open_stop(&e), Some(68000.), "{kind}");
        refused(&resize(&mut e, 1));
        let read = open_order_reads(&seen).pop().expect("the order is read");
        answer(&mut e, &read, named(unnamed(), "68000"));
        resized_with(&mut e, 2, Some("68000"));
    }
}

fn reconnected(e: &mut Engine<PhemexPerpetuals>, socket: SocketId) -> SocketId {
    e.handle(1002., Event::WsClosed { socket, code: 1006 });
    let closed: Vec<_> = e.drain_actions().collect();
    let (timer, at) = latest_timer(&closed).expect("reconnect timer");
    e.handle(at, Event::TimerFired { timer });
    let socket = (e.drain_actions())
        .find_map(|action| match action {
            Action::WsConnect {
                socket,
                channel: Some(safe_cex_engine::SocketChannel::Private),
                ..
            } => Some(socket),
            _ => None,
        })
        .expect("private reconnect");
    e.handle(at, Event::WsOpened { socket });
    let text = r#"{"id":999,"result":{"status":"success"}}"#;
    e.handle(at, Event::WsMessage { socket, text });
    e.drain_actions().for_each(drop);
    socket
}

/// "None" was known, and a stop may have been added elsewhere since.
#[test]
fn an_order_known_to_have_none_is_read_again_too() {
    for (listed, stop) in [("0", None), ("68000", Some("68000"))] {
        let (mut e, socket) = authenticated("OneWay");
        push(&mut e, socket, "incremental", live_row("old"));
        let seen = push(&mut e, socket, "incremental", unnamed());
        refused(&resize(&mut e, 1));
        let read = open_order_reads(&seen).pop().expect("the order is read");
        answer(&mut e, &read, named(unnamed(), listed));
        resized_with(&mut e, 2, stop);
    }
}

/// The list shows that the stop is gone.
#[test]
fn a_stop_the_list_no_longer_has_goes_with_its_leg() {
    let (mut e, socket) = authenticated("OneWay");
    push(&mut e, socket, "incremental", named(unnamed(), "68000"));
    let seen = push(&mut e, socket, "incremental", unnamed());
    let read = open_order_reads(&seen).pop().expect("the order is read");
    answer(&mut e, &read, live_row("old"));
    assert_eq!(open_stop(&e), None);
}

#[test]
fn a_row_that_names_none_is_resized_at_once() {
    let (mut e, socket) = authenticated("OneWay");
    let seen = push(&mut e, socket, "incremental", live_row("old"));
    assert!(open_order_reads(&seen).is_empty());
    assert_eq!(writes(&resize(&mut e, 1)).len(), 1);
}

/// Phemex moves the order itself, so nothing attached to it is left out.
#[test]
fn a_price_move_needs_no_answer() {
    let (mut e, socket) = authenticated("OneWay");
    ws_orders(&mut e, socket, vec![unnamed()]);
    let actions = command(
        &mut e,
        Command::AmendOrder {
            command: 1,
            id: "old".into(),
            price: Some(67900.),
            amount: None,
        },
    );
    let sent = writes(&actions);
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].url.contains("/g-orders/replace?"),
        "{}",
        sent[0].url
    );
}

#[test]
fn a_page_learns_from_its_source_which_orders_are_not_known() {
    for (row, sends) in [(unnamed(), false), (named(unnamed(), "0"), true)] {
        let (mut source, socket) = authenticated("OneWay");
        let seen = push(&mut source, socket, "incremental", row);
        let mut page = page();
        page.apply_frame(1002., source.snapshot_frame(1002.), true)
            .unwrap();
        page.drain_actions().for_each(drop);
        let actions = resize(&mut page, 1);
        if sends {
            assert_eq!(writes(&actions).len(), 1, "{actions:?}");
        } else {
            refused(&actions);
            assert!(requests(&actions).is_empty(), "a page reads nothing");
            // Its source does, without being asked, and the page then knows.
            let read = open_order_reads(&seen).pop().expect("the order is read");
            answer(&mut source, &read, named(unnamed(), "68000"));
            page.apply_frame(1101., source.snapshot_frame(1101.), true)
                .unwrap();
            page.drain_actions().for_each(drop);
            resized_with(&mut page, 2, Some("68000"));
        }
    }
}

/// A frame-fed engine: the browser's own, which opens no socket.
fn page() -> Engine<PhemexPerpetuals> {
    let mut e = support::prepared_engine(Options {
        key: Some("key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    e.set_frame_fed().unwrap();
    e.start(0.);
    let first = requests(&e.drain_actions().collect::<Vec<_>>()).remove(0);
    raw(&mut e, &first, PRODUCTS);
    e
}

/// An order of ours without a stop, which Phemex took as "old".
fn placed(e: &mut Engine<PhemexPerpetuals>) {
    let mut order = opts("mine");
    order.amount = 0.1;
    let actions = command(
        e,
        Command::PlaceOrders {
            command: 90,
            orders: vec![order],
        },
    );
    let create = writes(&actions).remove(0);
    let body = ack(&create, "old");
    assert!(body["data"].get("stopLossRp").is_none());
    done(&respond(e, &create, body)).unwrap();
}

#[test]
fn our_own_placement_says_what_it_has_until_a_row_reports_it() {
    let (mut e, _) = authenticated("OneWay");
    placed(&mut e);
    resized_with(&mut e, 1, None);

    // "0" once, then a row that leaves them out: a stop may have been added elsewhere.
    for first in [Some(live_row("old")), None] {
        let (mut e, socket) = authenticated("OneWay");
        placed(&mut e);
        if let Some(row) = first {
            push(&mut e, socket, "incremental", row);
        }
        let seen = push(&mut e, socket, "incremental", unnamed());
        refused(&resize(&mut e, 1));
        let read = open_order_reads(&seen).pop().expect("the order is read");
        answer(&mut e, &read, named(unnamed(), "68000"));
        resized_with(&mut e, 2, Some("68000"));
    }
}

/// The page sees no rows of its own: its source says when one has reported the order.
#[test]
fn a_page_trusts_its_own_placement_no_longer_either() {
    let (mut source, socket) = authenticated("OneWay");
    let mut page = page();
    let feed = |source: &mut Engine<PhemexPerpetuals>, page: &mut Engine<PhemexPerpetuals>| {
        page.apply_frame(1002., source.snapshot_frame(1002.), true)
            .unwrap();
        page.drain_actions().for_each(drop);
    };
    feed(&mut source, &mut page);
    placed(&mut page);
    push(&mut source, socket, "incremental", live_row("old"));
    feed(&mut source, &mut page);
    push(&mut source, socket, "incremental", unnamed());
    feed(&mut source, &mut page);
    refused(&resize(&mut page, 1));
}

/// Any message about the coin outdates the list, so it is read again without being asked for.
#[test]
fn a_list_overtaken_by_another_order_is_read_again() {
    let (mut e, socket) = authenticated("OneWay");
    let seen = push(&mut e, socket, "incremental", unnamed());
    let read = open_order_reads(&seen).pop().expect("the order is read");
    push(&mut e, socket, "incremental", live_row("other"));
    let body = json!({"code":0,"msg":"","data":{"rows":[named(unnamed(), "68000")]}}).to_string();
    let after = reply(&mut e, 1100., &read, 200, &body);
    assert_eq!(open_stop(&e), None, "an outdated list settles nothing");
    let (again, _) = native_amend::next_read(&mut e, after);
    let again = again.first().expect("it is read again");
    answer(&mut e, again, named(unnamed(), "68000"));
    resized_with(&mut e, 1, Some("68000"));
}

/// Placed with a stop, and the answer does not say that Phemex took it.
#[test]
fn a_placement_with_a_stop_its_answer_leaves_out_is_read_first() {
    let mut e = engine();
    let mut order = opts("mine");
    (order.amount, order.stop_loss) = (0.1, Some(68000.));
    let actions = command(
        &mut e,
        Command::PlaceOrders {
            command: 90,
            orders: vec![order],
        },
    );
    let create = writes(&actions).remove(0);
    done(&respond(&mut e, &create, ack(&create, "old"))).unwrap();
    let actions = resize(&mut e, 1);
    refused(&actions);
    let read = open_order_reads(&actions).pop().expect("the order is read");
    answer(&mut e, &read, named(unnamed(), "68000"));
    resized_with(&mut e, 2, Some("68000"));
}
