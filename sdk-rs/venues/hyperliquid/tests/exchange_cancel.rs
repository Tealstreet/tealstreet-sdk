//! TEAL-1190: one notice for each resting order Hyperliquid ends by itself.
mod support;
use safe_cex_engine::exchange_cancel::EXCHANGE_CANCEL;
use safe_cex_engine::{Action, LogEvent, Notice, SocketId, Value};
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
