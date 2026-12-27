//! TEAL-1190: one notice for each resting order Hyperliquid ends by itself.
mod support;
use safe_cex_engine::exchange_cancel::EXCHANGE_CANCEL;
use safe_cex_engine::{Action, Command, Event, LogEvent, Notice, SocketId, Value};
use support::*;

type Exchange = safe_cex_engine::Engine<safe_cex_venue_hyperliquid::Hyperliquid>;

fn row(oid: u32, more: &str, status: &str, at: f64) -> String {
    format!(
        r#"{{"channel":"orderUpdates","data":[{{"order":{{"coin":"BTC","oid":{oid},"side":"B","limitPx":"90","origSz":"304","timestamp":2000{more}}},"status":"{status}","statusTimestamp":{at}}}]}}"#
    )
}

/// Rests an order, ends it as `status` at 3000, and returns what the user is told.
fn ended(resting: &str, status: &str, at: f64) -> Vec<LogEvent> {
    let (mut e, s) = ready("disabled");
    let open = format!(r#","sz":"304"{resting}"#);
    message(&mut e, s, 2000., &row(9, &open, "open", 2000.));
    e.drain_actions().for_each(drop);
    cancelled(&mut e, s, status, at)
}

fn cancelled(e: &mut Exchange, s: SocketId, status: &str, at: f64) -> Vec<LogEvent> {
    // Live terminal rows can omit the type and flags the open row carried.
    let end = row(9, r#","sz":"239""#, status, at);
    message(e, s, 3000., &end);
    message(e, s, 3000., &end);
    told(e)
}

fn told(e: &mut Exchange) -> Vec<LogEvent> {
    e.drain_actions()
        .filter_map(|action| match action {
            Action::Notice(Notice::Event(event)) if event.code == "order.rejected" => Some(event),
            _ => None,
        })
        .collect()
}

fn field<'a>(event: &'a LogEvent, name: &str) -> Option<&'a Value> {
    event
        .fields
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value)
}

const LIMIT: &str = r#","orderType":"Limit","tif":"Gtc","reduceOnly":false,"isTrigger":false"#;

#[test]
fn a_part_filled_order_cancelled_for_margin_is_told_once_with_both_sizes() {
    let events = ended(LIMIT, "marginCanceled", 3000.);
    let [event] = &events[..] else {
        panic!("{events:?}")
    };
    for (name, value) in [
        (EXCHANGE_CANCEL, Value::from("margin")),
        ("orderId", "9".into()),
        ("amount", 304.0.into()),
        ("filled", 65.0.into()),
        ("remaining", 239.0.into()),
        ("venueCode", "marginCanceled".into()),
    ] {
        assert_eq!(field(event, name), Some(&value), "{name}");
    }
}

#[test]
fn every_status_hyperliquid_cancels_with_has_its_reason() {
    for (status, reason) in [
        ("reduceOnlyCanceled", "reduceOnly"),
        ("openInterestCapCanceled", "openInterestCap"),
        ("selfTradeCanceled", "selfTrade"),
        ("delistedCanceled", "delisted"),
        ("liquidatedCanceled", "liquidated"),
        ("vaultWithdrawalCanceled", "vaultWithdrawal"),
    ] {
        let events = ended(LIMIT, status, 3000.);
        assert_eq!(events.len(), 1, "{status}");
        assert_eq!(field(&events[0], EXCHANGE_CANCEL), Some(&reason.into()));
    }
}

#[test]
fn asked_for_and_protective_cancels_are_silent() {
    for status in ["canceled", "siblingFilledCanceled", "scheduledCancel"] {
        assert!(ended(LIMIT, status, 3000.).is_empty(), "{status}");
    }
    let stop = r#","orderType":"Stop Market","triggerPx":"80","reduceOnly":true,"isTrigger":true"#;
    assert!(ended(stop, "reduceOnlyCanceled", 3000.).is_empty());
}

#[test]
fn a_wrong_computer_clock_changes_nothing() {
    // Hyperliquid's time two minutes behind this computer's, then two minutes ahead. `ended`
    // sends the row twice, so a replay is still silent.
    for offset in [-120_000., 120_000.] {
        let events = ended(LIMIT, "marginCanceled", 3000. + offset);
        assert_eq!(events.len(), 1, "{offset} {events:?}");
    }
}

#[test]
fn an_order_nothing_here_knows_is_silent() {
    let (mut e, s) = ready("disabled");
    e.drain_actions().for_each(drop);
    assert!(cancelled(&mut e, s, "marginCanceled", 3000.).is_empty());
}

/// Reconnects and answers the open-orders read that follows with `orders`.
fn read_orders(e: &mut Exchange, socket: SocketId, orders: &str) -> SocketId {
    // `reconnect` looks for its own timer among the undrained actions.
    e.drain_actions().for_each(drop);
    let (socket, _) = reconnect(e, socket, 2100.);
    let read = prepared_now(e).into_iter().find_map(|action| match action {
        Action::Http(request) if kind(&request) == "frontendOpenOrders" => Some(request),
        _ => None,
    });
    reply(e, &read.expect("orders read"), 200, orders);
    e.drain_actions().for_each(drop);
    socket
}

const PLACED: &str = r#","sz":"304","triggerPx":"95","orderType":"Stop Limit","isTrigger":true"#;
const TRIGGERED: &str =
    r#""sz":"304","orderType":"Stop Limit","tif":"Gtc","isTrigger":false,"triggerPx":"0.0""#;
const UNTYPED: &str = r#","sz":"304""#;

fn read_row(more: &str) -> String {
    format!(
        r#"[{{"coin":"BTC","oid":9,"side":"B","limitPx":"90","origSz":"304","timestamp":2000,{more}}}]"#
    )
}

#[test]
fn a_triggered_stop_limit_is_silent_however_its_last_row_reads() {
    for typed in [true, false] {
        for read in [true, false] {
            for trigger_row in [true, false] {
                let (mut e, mut s) = ready("disabled");
                message(&mut e, s, 2000., &row(9, PLACED, "open", 2000.));
                if trigger_row {
                    message(&mut e, s, 2050., &row(9, UNTYPED, "triggered", 2050.));
                }
                if read {
                    s = read_orders(&mut e, s, &read_row(TRIGGERED));
                    // The read keeps no trace of the stop on the stored order.
                    let stored = e.store().order("9").expect("listed");
                    assert_eq!(stored.kind, safe_cex_engine::model::OrderType::Limit);
                }
                let last = if typed {
                    r#","sz":"304","orderType":"Stop Limit","isTrigger":false"#
                } else {
                    UNTYPED
                };
                let end = row(9, last, "reduceOnlyCanceled", 30_000.);
                message(&mut e, s, 30_000., &end);
                message(&mut e, s, 30_000., &end);
                assert!(told(&mut e).is_empty(), "{typed} {read} {trigger_row}");
            }
        }
    }
}

#[test]
fn a_stop_limit_first_seen_after_its_trigger_is_silent() {
    let end = row(9, UNTYPED, "reduceOnlyCanceled", 30_000.);
    let (mut e, s) = ready("disabled");
    let s = read_orders(&mut e, s, &read_row(TRIGGERED));
    message(&mut e, s, 30_000., &end);
    assert!(told(&mut e).is_empty());

    let (mut e, s) = ready("disabled");
    message(&mut e, s, 2000., &row(9, UNTYPED, "triggered", 2000.));
    assert!(e.store().order("9").is_some());
    message(&mut e, s, 3000., &end);
    assert!(told(&mut e).is_empty());
}

#[test]
fn a_plain_limit_read_from_the_open_orders_is_still_told_once() {
    let (mut e, s) = ready("disabled");
    message(&mut e, s, 2000., &row(9, UNTYPED, "open", 2000.));
    let limit = r#""sz":"304","orderType":"Limit","tif":"Gtc","reduceOnly":false,"isTrigger":false,"triggerPx":"0.0""#;
    let s = read_orders(&mut e, s, &read_row(limit));
    let end = row(9, UNTYPED, "marginCanceled", 30_000.);
    message(&mut e, s, 30_000., &end);
    message(&mut e, s, 30_000., &end);
    assert_eq!(told(&mut e).len(), 1);
}

/// Another device's limit order, cancelled before any row named its type.
#[test]
fn an_order_only_ever_seen_as_an_untyped_open_row_is_told_once() {
    let (mut e, s) = ready("disabled");
    message(&mut e, s, 2000., &row(9, UNTYPED, "open", 2000.));
    let end = row(9, UNTYPED, "marginCanceled", 3000.);
    message(&mut e, s, 3000., &end);
    message(&mut e, s, 3000., &end);
    assert_eq!(told(&mut e).len(), 1);
}

#[test]
fn a_replay_after_many_other_cancels_is_silent() {
    let (mut e, s) = ready("disabled");
    let end = |oid| row(oid, r#","sz":"304""#, "marginCanceled", 3000.);
    // More than the engine remembers having told.
    for oid in 100..170 {
        message(
            &mut e,
            s,
            2000.,
            &row(oid, &format!(r#","sz":"304"{LIMIT}"#), "open", 2000.),
        );
        message(&mut e, s, 3000., &end(oid));
    }
    assert_eq!(told(&mut e).len(), 70);
    message(&mut e, s, 3000., &end(100));
    assert!(told(&mut e).is_empty());
}

#[test]
fn both_channels_carrying_one_cancel_tell_it_once() {
    let (mut e, s) = ready("disabled");
    message(
        &mut e,
        s,
        2000.,
        &row(9, &format!(r#","sz":"304"{LIMIT}"#), "open", 2000.),
    );
    let end = row(9, r#","sz":"239""#, "marginCanceled", 3000.);
    message(&mut e, s, 3000., &end);
    message(&mut e, s, 3000., &end.replace("orderUpdates", "userEvents"));
    assert_eq!(told(&mut e).len(), 1);
}

#[test]
fn an_order_known_only_by_the_client_id_it_was_sent_with_is_told_once() {
    const CLOID: &str = "0x0000000000000000000000000000000c";
    let (mut e, s) = ready("disabled");
    let order = serde_json::from_value(serde_json::json!({
        "symbol":"BTC-PERP","type":"limit","side":"buy","price":80,"amount":1,"clientOrderId":CLOID
    }));
    let orders = vec![order.unwrap()];
    e.handle(
        2001.,
        Event::Command(Command::PlaceOrders { command: 7, orders }),
    );
    let actions = e.drain_plain().collect();
    let end = safe_cex_engine::test_support::dispatch_now(&e) + 334.;
    let sent = advance_packet_timers(&mut e, actions, end);
    let write = sent.iter().find_map(|action| match action {
        Action::Http(request) if request.url.ends_with("/exchange") => Some(request.clone()),
        _ => None,
    });
    let answer = format!(
        r#"{{"status":"ok","response":{{"type":"order","data":{{"statuses":[{{"resting":{{"oid":9,"cloid":"{CLOID}"}}}}]}}}}}}"#
    );
    reply(&mut e, &write.expect("sent"), 200, &answer);
    // An open-orders read that no longer lists the order drops it before its cancel arrives.
    let s = read_orders(&mut e, s, "[]");
    assert!(e.store().order("9").is_none());
    let end = row(
        9,
        &format!(r#","sz":"304","cloid":"{CLOID}""#),
        "marginCanceled",
        3000.,
    );
    message(&mut e, s, 3000., &end);
    message(&mut e, s, 3000., &end);
    assert_eq!(told(&mut e).len(), 1);
}
