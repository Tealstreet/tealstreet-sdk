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

/// Kraken frames carry nothing that orders them against an amend ack (no amend id,
/// no edit sequence), so no frame is held back: one the socket sent before the edit
/// shows until the frames behind it, ending with the edit's own event, arrive.
#[test]
fn a_frame_sent_before_the_edit_shows_until_the_edits_own_event() {
    let (mut e, _, private) = ready(false);
    let s = private.unwrap();
    let r = amend(&mut e, 8, "O-100", Some(98.5), Some(3.));
    reply(&mut e, &r, ACK);
    assert!(finished(&mut e, 8));
    assert_eq!(row(&e, "O-100"), (98.5, 3., 0.5, 2.5));
    frame(
        &mut e,
        s,
        r#"{"order_id":"O-100","symbol":"BTC/USD","side":"buy","order_type":"limit","order_qty":2,"cum_qty":0.7,"last_qty":0.2,"last_price":99,"exec_id":"T-1","exec_type":"trade","limit_price":99,"timestamp":"2023-11-14T22:13:05Z"}"#,
    );
    assert_eq!(row(&e, "O-100"), (99., 2., 0.7, 1.3));
    frame(
        &mut e,
        s,
        r#"{"order_id":"O-100","symbol":"BTC/USD","side":"buy","order_type":"limit","order_qty":3,"cum_qty":0.7,"exec_type":"amended","limit_price":98.5,"post_only":true,"timestamp":"2023-11-14T22:13:06Z"}"#,
    );
    assert_eq!(row(&e, "O-100"), (98.5, 3., 0.7, 2.3));
}

/// Codex review on #4024: an external amend sent before ours but delivered after
/// the proof is not mistaken for ours; it shows until our own event follows it.
#[test]
fn a_delayed_external_amended_event_shows_until_our_own_event() {
    let (mut e, _, private) = ready(false);
    let s = private.unwrap();
    let r = amend(&mut e, 9, "O-100", Some(98.5), None);
    reply(&mut e, &r, ACK);
    assert!(finished(&mut e, 9));
    amended(&mut e, s, 97., 2., 10);
    assert_eq!(row(&e, "O-100"), (97., 2., 0.5, 1.5));
    amended(&mut e, s, 98.5, 2., 11);
    assert_eq!(row(&e, "O-100"), (98.5, 2., 0.5, 1.5));
}

/// Codex review on #4024: with two proven amends and one `amended` event lost, a
/// census reading the proven value must not leave later updates' prices discarded.
#[test]
fn a_lost_amended_event_never_holds_back_later_updates() {
    let (mut e, _, private) = ready(false);
    let s = private.unwrap();
    let r = amend(&mut e, 10, "O-100", Some(98.5), None);
    reply(&mut e, &r, ACK);
    assert!(finished(&mut e, 10));
    let r = amend(&mut e, 11, "O-100", Some(97.), None);
    reply(&mut e, &r, ACK);
    assert!(finished(&mut e, 11));
    // The first amend's event never arrives; the second's does.
    amended(&mut e, s, 97., 2., 10);
    assert_eq!(row(&e, "O-100"), (97., 2., 0.5, 1.5));
    message(
        &mut e,
        s,
        r#"{"channel":"executions","type":"update","data":[{"order_id":"O-100","symbol":"BTC/USD","side":"buy","order_type":"limit","order_qty":2,"cum_qty":0.5,"exec_type":"status","limit_price":97,"timestamp":"2023-11-14T22:13:11Z"}]}"#,
    );
    let timer = e
        .drain_plain()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if at_ms == NOW + 1000. => Some(timer),
            _ => None,
        })
        .expect("the census throttle");
    e.handle(NOW + 1000., Event::TimerFired { timer });
    let read = requests(&mut e)
        .into_iter()
        .find(|r| r.url.ends_with("OpenOrders"))
        .expect("an order census");
    reply(
        &mut e,
        &read,
        &OPEN.replace(r#""price":"99""#, r#""price":"97""#),
    );
    assert_eq!(row(&e, "O-100").0, 97.);
    frame(
        &mut e,
        s,
        r#"{"order_id":"O-100","symbol":"BTC/USD","side":"buy","order_type":"limit","order_qty":2,"cum_qty":0.5,"exec_type":"status","limit_price":95,"timestamp":"2023-11-14T22:13:12Z"}"#,
    );
    assert_eq!(row(&e, "O-100").0, 95., "a later update lands");
}

#[test]
fn a_census_after_the_proof_is_authoritative() {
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
    // A frame sent before the edit shows until the census (or a later frame).
    assert_eq!(row(&e, "O-100"), (99., 2., 0.5, 1.5));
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

#[test]
fn editing_back_to_the_earlier_price_ends_on_the_second_edits_event() {
    let (mut e, _, private) = ready(false);
    let s = private.unwrap();
    let r = amend(&mut e, 14, "O-100", Some(98.5), None);
    reply(&mut e, &r, ACK);
    assert!(finished(&mut e, 14));
    let r = amend(&mut e, 15, "O-100", Some(99.), None);
    reply(&mut e, &r, ACK);
    assert!(finished(&mut e, 15));
    assert_eq!(row(&e, "O-100"), (99., 2., 0.5, 1.5));
    // The first edit's own event shows until the second edit's follows it.
    amended(&mut e, s, 98.5, 2., 10);
    assert_eq!(row(&e, "O-100"), (98.5, 2., 0.5, 1.5));
    amended(&mut e, s, 99., 2., 11);
    assert_eq!(row(&e, "O-100"), (99., 2., 0.5, 1.5));
}

/// CodeRabbit on #4024: Kraken quantities and prices are exact decimals, so a
/// row a frame moved by less than a float tolerance has still changed.
#[test]
fn a_frame_moving_the_row_by_a_hair_is_newer_than_the_proof() {
    let (mut e, _, private) = ready(false);
    let s = private.unwrap();
    let r = amend(&mut e, 16, "O-100", Some(98.5), None);
    amended(&mut e, s, 99.00000001, 2., 10);
    reply(&mut e, &r, ACK);
    assert!(finished(&mut e, 16));
    assert_eq!(row(&e, "O-100").0, 99.00000001);
}

/// CodeRabbit on #4024: a signature retry is a new send, so the comparison is
/// taken again from the row as it is resent.
#[test]
fn a_signature_retry_compares_against_the_row_as_resent() {
    let (mut e, _, private) = ready(false);
    let s = private.unwrap();
    let r = amend(&mut e, 17, "O-100", Some(98.5), None);
    amended(&mut e, s, 97., 2., 10);
    reply(
        &mut e,
        &r,
        r#"{"error":["EAPI:Invalid signature"],"result":{}}"#,
    );
    let retry = requests(&mut e)
        .into_iter()
        .find(|r| r.url.ends_with("/AmendOrder"))
        .expect("the AmendOrder is resent");
    reply(&mut e, &retry, ACK);
    assert!(finished(&mut e, 17));
    assert_eq!(row(&e, "O-100").0, 98.5, "sent after that frame, so newer");
}
