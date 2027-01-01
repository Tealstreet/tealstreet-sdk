//! Phemex names an order's stop loss and take profit in every row, "0" for none. A row that
//! leaves them out says nothing, so an edit that cancels the order and places it again waits
//! until they are known: it would otherwise place it without them.
use super::*;

const UNREAD: &str = "Phemex hasn’t confirmed this order’s stop loss and take profit yet, so it wasn’t changed. Try again in a moment.";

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

#[test]
fn a_resize_waits_for_the_stop_a_row_left_out_and_then_keeps_it() {
    let (mut e, socket) = authenticated("OneWay");
    ws_orders(&mut e, socket, vec![live_row("old")]);
    let actions = resize(&mut e, 1);
    refused(&actions);
    assert_eq!(e.store().order("old").unwrap().status, OrderStatus::Open);

    // The refusal asks for the order, so the next try knows.
    let read = open_order_reads(&actions).pop().expect("the order is read");
    let listed = named(live_row("old"), "68000");
    let body = json!({"code":0,"msg":"","data":{"rows":[listed]}}).to_string();
    reply(&mut e, 1100., &read, 200, &body);
    assert_eq!(e.store().order("old").unwrap().stop_loss, Some(68000.));
    assert!(e.store().order("old__stop_loss").is_some());

    let cancel = writes(&resize(&mut e, 2)).remove(0);
    assert!(cancel.url.contains("/g-orders/cancel?"), "{}", cancel.url);
    let replaced = respond(
        &mut e,
        &cancel,
        json!({"code":0,"data":{"orderID":"old","ordStatus":"Canceled","cumQtyRq":"0"}}),
    );
    let replacement = &writes(&replaced)[0];
    assert_eq!(p(replacement, "stopLossRp").as_deref(), Some("68000"));
    assert_eq!(p(replacement, "orderQtyRq").as_deref(), Some("0.2"));
}

#[test]
fn a_row_that_names_none_is_resized_at_once() {
    let (mut e, socket) = authenticated("OneWay");
    ws_orders(&mut e, socket, vec![named(live_row("old"), "0")]);
    assert_eq!(writes(&resize(&mut e, 1)).len(), 1);
    // A later row that leaves them out takes nothing back.
    let (mut e, socket) = authenticated("OneWay");
    ws_orders(&mut e, socket, vec![named(live_row("old"), "0")]);
    ws_orders(&mut e, socket, vec![live_row("old")]);
    assert_eq!(writes(&resize(&mut e, 1)).len(), 1);
}

/// Phemex moves the order itself, so nothing attached to it is left out.
#[test]
fn a_price_move_needs_no_answer() {
    let (mut e, socket) = authenticated("OneWay");
    ws_orders(&mut e, socket, vec![live_row("old")]);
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
    for (row, sends) in [
        (live_row("old"), false),
        (named(live_row("old"), "0"), true),
    ] {
        let (mut source, socket) = authenticated("OneWay");
        ws_orders(&mut source, socket, vec![row]);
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
