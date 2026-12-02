// TEAL-219: a proven Kraken Spot AmendOrder moves the stored order row at once.
mod spot_support;
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Notice, SocketId};
use safe_cex_venue_kraken::KrakenSpot;
use spot_support::*;

const ACK: &str = r#"{"error":[],"result":{"amend_id":"AMEND-1"}}"#;

fn amend(
    e: &mut Engine<KrakenSpot>,
    command: u32,
    id: &str,
    price: Option<f64>,
    amount: Option<f64>,
) -> HttpRequest {
    e.handle(
        NOW,
        Event::Command(Command::AmendOrder {
            command,
            id: id.into(),
            price,
            amount,
        }),
    );
    requests(e)
        .into_iter()
        .find(|r| r.url.ends_with("/AmendOrder"))
        .expect("an AmendOrder write")
}
/// (price, amount, filled, remaining) of a stored row.
fn row(e: &Engine<KrakenSpot>, id: &str) -> (f64, f64, f64, f64) {
    let o = e.store().order(id).expect("stored row");
    (o.price, o.amount, o.filled, o.remaining)
}
fn finished(e: &mut Engine<KrakenSpot>, command: u32) -> bool {
    e.drain_plain().any(
        |a| matches!(a, Action::Notice(Notice::CommandDone { command: c, .. }) if c == command),
    )
}
fn frame(e: &mut Engine<KrakenSpot>, s: SocketId, row: &str) {
    message(
        e,
        s,
        &format!(r#"{{"channel":"executions","type":"update","data":[{row}]}}"#),
    );
    e.drain_plain().for_each(drop);
}
/// A user amend's own execution event, as Kraken WS v2 reports it.
fn amended(e: &mut Engine<KrakenSpot>, s: SocketId, price: f64, qty: f64, second: u32) {
    frame(
        e,
        s,
        &format!(
            r#"{{"order_id":"O-100","symbol":"BTC/USD","side":"buy","order_type":"limit","order_qty":{qty},"cum_qty":0.5,"exec_type":"amended","limit_price":{price},"post_only":true,"timestamp":"2023-11-14T22:13:{second:02}Z"}}"#
        ),
    );
}

#[test]
fn proven_amend_moves_price_and_total_size_with_the_private_socket_down() {
    let (mut e, _, _) = ready_without_private_open();
    assert_eq!(row(&e, "O-100"), (99., 2., 0.5, 1.5));
    let r = amend(&mut e, 1, "O-100", Some(98.5), Some(3.));
    // Nothing moves before the venue proves the edit.
    assert_eq!(row(&e, "O-100"), (99., 2., 0.5, 1.5));
    reply(&mut e, &r, ACK);
    assert!(finished(&mut e, 1));
    // `order_qty` is the order's total size; the filled part stays filled.
    assert_eq!(row(&e, "O-100"), (98.5, 3., 0.5, 2.5));

    let r = amend(&mut e, 2, "O-100", Some(97.), None);
    reply(&mut e, &r, ACK);
    assert!(finished(&mut e, 2));
    assert_eq!(row(&e, "O-100"), (97., 3., 0.5, 2.5));

    let r = amend(&mut e, 3, "O-100", None, Some(1.));
    reply(&mut e, &r, ACK);
    assert!(finished(&mut e, 3));
    assert_eq!(row(&e, "O-100"), (97., 1., 0.5, 0.5));
}

#[test]
fn proven_trigger_amend_moves_the_trigger_price() {
    for raw in ["stop-loss", "take-profit"] {
        let (mut e, _, private) = ready(false);
        message(
            &mut e,
            private.unwrap(),
            &format!(
                r#"{{"channel":"executions","type":"snapshot","data":[{{"order_id":"TRIGGER","symbol":"BTC/USD","side":"sell","order_type":"{raw}","order_qty":2,"cum_qty":0,"trigger_price":99}}]}}"#
            ),
        );
        e.drain_plain().for_each(drop);
        let moved = if raw == "take-profit" { 103. } else { 97. };
        let r = amend(&mut e, 4, "TRIGGER", Some(moved), None);
        assert!(r.body.as_deref().unwrap().contains("trigger_price="));
        reply(&mut e, &r, ACK);
        assert!(finished(&mut e, 4));
        assert_eq!(row(&e, "TRIGGER"), (moved, 2., 0., 2.));
    }
}

#[test]
fn refused_or_unproven_amend_leaves_the_row() {
    for body in [
        r#"{"error":["EOrder:Invalid price"],"result":{}}"#,
        r#"{"error":[],"result":{}}"#,
        r#"{"error":[],"result":{"amend_id":""}}"#,
    ] {
        let (mut e, _, _) = ready_without_private_open();
        let r = amend(&mut e, 5, "O-100", Some(98.5), Some(3.));
        reply(&mut e, &r, body);
        assert!(!finished(&mut e, 5));
        assert_eq!(row(&e, "O-100"), (99., 2., 0.5, 1.5), "{body}");
    }
}

#[test]
fn a_size_at_or_below_the_filled_part_waits_for_the_venue() {
    // Kraken cancels the remainder of such an order; only a frame or census shows its end.
    let (mut e, _, _) = ready_without_private_open();
    let r = amend(&mut e, 6, "O-100", None, Some(0.5));
    reply(&mut e, &r, ACK);
    assert!(finished(&mut e, 6));
    assert_eq!(row(&e, "O-100"), (99., 2., 0.5, 1.5));
}

#[test]
fn a_frame_landing_between_plan_and_proof_is_newer_than_the_proof() {
    let (mut e, _, private) = ready(false);
    let s = private.unwrap();
    let r = amend(&mut e, 7, "O-100", Some(98.5), Some(3.));
    // An edit made elsewhere lands before this edit's ack is handled.
    amended(&mut e, s, 97., 2.5, 10);
    assert_eq!(row(&e, "O-100"), (97., 2.5, 0.5, 2.0));
    reply(&mut e, &r, ACK);
    assert!(finished(&mut e, 7));
    assert_eq!(row(&e, "O-100"), (97., 2.5, 0.5, 2.0));
}

#[test]
fn a_stale_frame_after_the_proof_keeps_the_edit_but_advances_fills() {
    let (mut e, _, private) = ready(false);
    let s = private.unwrap();
    let r = amend(&mut e, 8, "O-100", Some(98.5), Some(3.));
    reply(&mut e, &r, ACK);
    assert!(finished(&mut e, 8));
    assert_eq!(row(&e, "O-100"), (98.5, 3., 0.5, 2.5));
    // A fill the socket sent before the edit still reads the old price and size.
    frame(
        &mut e,
        s,
        r#"{"order_id":"O-100","symbol":"BTC/USD","side":"buy","order_type":"limit","order_qty":2,"cum_qty":0.7,"last_qty":0.2,"last_price":99,"exec_id":"T-1","exec_type":"trade","limit_price":99,"timestamp":"2023-11-14T22:13:05Z"}"#,
    );
    assert_eq!(row(&e, "O-100"), (98.5, 3., 0.7, 2.3));
    // The edit's own event lands, then a genuine later edit does too.
    frame(
        &mut e,
        s,
        r#"{"order_id":"O-100","symbol":"BTC/USD","side":"buy","order_type":"limit","order_qty":3,"cum_qty":0.7,"exec_type":"amended","limit_price":98.5,"post_only":true,"timestamp":"2023-11-14T22:13:06Z"}"#,
    );
    assert_eq!(row(&e, "O-100"), (98.5, 3., 0.7, 2.3));
    frame(
        &mut e,
        s,
        r#"{"order_id":"O-100","symbol":"BTC/USD","side":"buy","order_type":"limit","order_qty":2.5,"cum_qty":0.7,"exec_type":"amended","limit_price":97,"post_only":true,"timestamp":"2023-11-14T22:13:07Z"}"#,
    );
    assert_eq!(row(&e, "O-100"), (97., 2.5, 0.7, 1.8));
}

#[test]
fn editing_back_to_the_earlier_price_keeps_the_first_edits_frame_out() {
    let (mut e, _, private) = ready(false);
    let s = private.unwrap();
    let r = amend(&mut e, 9, "O-100", Some(98.5), None);
    reply(&mut e, &r, ACK);
    assert!(finished(&mut e, 9));
    let r = amend(&mut e, 10, "O-100", Some(99.), None);
    reply(&mut e, &r, ACK);
    assert!(finished(&mut e, 10));
    assert_eq!(row(&e, "O-100"), (99., 2., 0.5, 1.5));
    // The first edit's own event predates the second edit.
    amended(&mut e, s, 98.5, 2., 10);
    assert_eq!(row(&e, "O-100"), (99., 2., 0.5, 1.5));
    amended(&mut e, s, 99., 2., 11);
    assert_eq!(row(&e, "O-100"), (99., 2., 0.5, 1.5));
    amended(&mut e, s, 97., 2., 12);
    assert_eq!(row(&e, "O-100"), (97., 2., 0.5, 1.5));
}

#[test]
fn a_census_reading_another_value_ends_the_fence() {
    let (mut e, _, private) = ready(false);
    let s = private.unwrap();
    let r = amend(&mut e, 11, "O-100", Some(98.5), None);
    reply(&mut e, &r, ACK);
    assert!(finished(&mut e, 11));
    // A non-amend frame arms the 1 s order census.
    message(
        &mut e,
        s,
        r#"{"channel":"executions","type":"update","data":[{"order_id":"O-100","symbol":"BTC/USD","side":"buy","order_type":"limit","order_qty":2,"cum_qty":0.5,"exec_type":"status","limit_price":99,"timestamp":"2023-11-14T22:13:05Z"}]}"#,
    );
    let timer = e
        .drain_plain()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if at_ms == NOW + 1000. => Some(timer),
            _ => None,
        })
        .expect("the census throttle");
    assert_eq!(row(&e, "O-100"), (98.5, 2., 0.5, 1.5));
    e.handle(NOW + 1000., Event::TimerFired { timer });
    let read = requests(&mut e)
        .into_iter()
        .find(|r| r.url.ends_with("OpenOrders"))
        .expect("an order census");
    reply(
        &mut e,
        &read,
        &OPEN.replace(r#""price":"99""#, r#""price":"96""#),
    );
    assert_eq!(row(&e, "O-100"), (96., 2., 0.5, 1.5));
    // With the fence gone, a status frame moves the row again.
    frame(
        &mut e,
        s,
        r#"{"order_id":"O-100","symbol":"BTC/USD","side":"buy","order_type":"limit","order_qty":2,"cum_qty":0.5,"exec_type":"status","limit_price":95,"timestamp":"2023-11-14T22:13:08Z"}"#,
    );
    assert_eq!(row(&e, "O-100"), (95., 2., 0.5, 1.5));
}

#[test]
fn a_queued_amend_compares_against_the_row_as_it_is_sent() {
    let (mut e, _, private) = ready(false);
    let s = private.unwrap();
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 12,
            orders: vec![
                serde_json::from_str(
                    r#"{"symbol":"XBT/USD","type":"limit","side":"buy","amount":1,"price":90}"#,
                )
                .unwrap(),
            ],
        }),
    );
    let place = requests(&mut e).pop().expect("the AddOrder write");
    e.handle(
        NOW,
        Event::Command(Command::AmendOrder {
            command: 13,
            id: "O-100".into(),
            price: Some(98.5),
            amount: None,
        }),
    );
    assert!(requests(&mut e).is_empty());
    // An edit made elsewhere lands while this amend waits behind the placement.
    amended(&mut e, s, 97., 2., 10);
    reply(&mut e, &place, r#"{"error":[],"result":{"txid":["NEW"]}}"#);
    let sent = requests(&mut e)
        .into_iter()
        .find(|r| r.url.ends_with("/AmendOrder"))
        .expect("the queued AmendOrder write");
    reply(&mut e, &sent, ACK);
    assert!(finished(&mut e, 13));
    // The amend was sent after that edit, so its proof is the newer one.
    assert_eq!(row(&e, "O-100"), (98.5, 2., 0.5, 1.5));
}
