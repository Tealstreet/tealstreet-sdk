//! TEAL-1129: `orderStatus` answers `unknownOid` for seconds about a stop that
//! `frontendOpenOrders` lists as resting. Replays both recorded answers.
mod support;
use safe_cex_engine::{
    Action, Command, Engine, Event, HttpRequest, Notice, Outcome, SocketId, VenueError,
};
use safe_cex_venue_hyperliquid::Hyperliquid;
use serde_json::{Value, json};
use support::*;

const CLOID: &str = "0x0000000000000000000000000000000c";
const TAKE_PROFIT: &str = "Take Profit Market";
const UNKNOWN: &str = r#"{"status":"unknownOid"}"#;
const SUCCESS: &str =
    r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#;
const MISSED: &str = r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":[{"error":"Order was never placed, already canceled, or filled. asset=0"}]}}}"#;
const WAITING: &str =
    r#"{"status":"ok","response":{"type":"order","data":{"statuses":["waitingForTrigger"]}}}"#;

/// A full-position trigger as `frontendOpenOrders` lists it.
fn row(oid: u64, kind: &str, trigger: f64) -> Value {
    json!({"coin":"BTC","side":"A","limitPx":"70","sz":"0","oid":oid,"timestamp":1,
        "triggerCondition":"","isTrigger":true,"triggerPx":trigger.to_string(),"children":[],
        "isPositionTpsl":true,"reduceOnly":true,"orderType":kind,"origSz":"0","tif":null,
        "cloid":CLOID})
}
fn resting(row: &Value) -> Engine<Hyperliquid> {
    resting_on(row).0
}
fn resting_on(row: &Value) -> (Engine<Hyperliquid>, SocketId) {
    let (mut e, socket) = ready("disabled");
    let frame = json!({"channel":"orderUpdates","data":[{"order":row,"status":"open"}]});
    message(&mut e, socket, 1500., &frame.to_string());
    prepared_now(&mut e);
    (e, socket)
}
fn now(e: &Engine<Hyperliquid>) -> f64 {
    safe_cex_engine::test_support::dispatch_now(e).max(2000.)
}
fn run(e: &mut Engine<Hyperliquid>) -> Vec<Action> {
    let actions = prepared_now(e);
    let until = now(e) + 334.;
    advance_packet_timers(e, actions, until)
}
fn amend(e: &mut Engine<Hyperliquid>, price: Option<f64>) -> Vec<Action> {
    let command = Command::AmendOrder {
        command: 9,
        id: "50".into(),
        price,
        amount: None,
    };
    e.handle(now(e), Event::Command(command));
    run(e)
}
fn requests(actions: &[Action], wanted: &str) -> Vec<HttpRequest> {
    let of = |r: &HttpRequest| match r.url.ends_with("/exchange") {
        true => "write".to_owned(),
        false => kind(r),
    };
    let http = actions.iter().filter_map(|a| match a {
        Action::Http(r) => Some(r),
        _ => None,
    });
    http.filter(|r| of(r) == wanted).cloned().collect()
}
fn one(actions: &[Action], wanted: &str) -> HttpRequest {
    let mut found = requests(actions, wanted);
    assert_eq!(found.len(), 1, "{wanted}: {:?}", failure(actions));
    found.remove(0)
}
fn body(request: &HttpRequest) -> Value {
    serde_json::from_str(request.body.as_deref().unwrap()).unwrap()
}
fn failure(actions: &[Action]) -> Option<VenueError> {
    actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { command: 9, error }) => Some(error.clone()),
        _ => None,
    })
}
/// Answers the lookup with `unknownOid`, then the open orders with `rows`.
fn unknown_then(e: &mut Engine<Hyperliquid>, actions: &[Action], rows: &[Value]) -> Vec<Action> {
    assert!(requests(actions, "write").is_empty());
    reply(e, &one(actions, "orderStatus"), 200, UNKNOWN);
    let actions = run(e);
    assert!(requests(&actions, "write").is_empty(), "nothing sent yet");
    let list = one(&actions, "frontendOpenOrders");
    reply(e, &list, 200, &Value::from(rows.to_vec()).to_string());
    run(e)
}
fn assert_cancels(actions: &[Action], oid: u64) -> HttpRequest {
    let cancel = one(actions, "write");
    assert_eq!(cancelled_oids(&body(&cancel)["action"]), [oid]);
    cancel
}
fn assert_not_sent(actions: &[Action], text: &str) {
    assert!(requests(actions, "write").is_empty(), "{actions:?}");
    let error = failure(actions).expect("refused");
    assert_eq!(
        error.outcome,
        Some(Outcome::NotSent),
        "{}",
        serde_json::to_string(&error).unwrap()
    );
    assert!(error.message.contains(text), "{}", error.message);
}

/// Answers a write, then runs long enough for a stop move to look for its new stop.
fn answer(e: &mut Engine<Hyperliquid>, write: &HttpRequest, text: &str) -> Vec<Action> {
    reply(e, write, 200, text);
    run(e)
}
fn assert_places(actions: &[Action], tag: &str, trigger: f64) -> HttpRequest {
    let place = one(actions, "write");
    let orders = body(&place)["action"]["orders"].clone();
    assert_eq!(orders.as_array().unwrap().len(), 1);
    assert_eq!(orders[0]["t"]["trigger"]["tpsl"], tag);
    assert_eq!(orders[0]["t"]["trigger"]["triggerPx"], trigger.to_string());
    place
}
/// A whole stop's new order goes first (TEAL-1158): accepts it and lists it as `oid`.
fn new_stop_listed(
    e: &mut Engine<Hyperliquid>,
    socket: SocketId,
    actions: &[Action],
    oid: u64,
    trigger: f64,
) -> Vec<Action> {
    let place = assert_places(actions, "sl", trigger);
    reply(e, &place, 200, WAITING);
    let mut new = row(oid, "Stop Market", trigger);
    new["cloid"] = body(&place)["action"]["orders"][0]["c"].clone();
    let frame = json!({"channel":"orderUpdates","data":[{"order":new,"status":"open"}]});
    let at = now(e);
    message(e, socket, at, &frame.to_string());
    run(e)
}
fn done(actions: &[Action]) -> bool {
    let done = |a: &Action| matches!(a, Action::Notice(Notice::CommandDone { command: 9, .. }));
    actions.iter().any(done)
}

#[test]
fn a_whole_stop_the_lookup_does_not_know_is_moved_from_the_open_orders() {
    // A cancel that no longer finds the old stop leaves the new one, already listed, in place.
    for answered in [SUCCESS, MISSED] {
        let row = row(50, "Stop Market", 80.);
        let (mut e, socket) = resting_on(&row);
        let actions = amend(&mut e, Some(82.));
        let actions = unknown_then(&mut e, &actions, &[row]);
        let actions = new_stop_listed(&mut e, socket, &actions, 60, 82.);
        let cancel = assert_cancels(&actions, 50);
        let mut actions = answer(&mut e, &cancel, answered);
        if answered == MISSED {
            answer_final(&mut e, &one(&actions, "orderStatus"), "canceled", 0., 0.);
            actions = run(&mut e);
            actions = answer_open_orders(&mut e, &actions, &[]);
        }
        assert!(done(&actions), "{answered}: {:?}", failure(&actions));
        assert!(requests(&actions, "write").is_empty(), "one replacement");
        assert!(e.store().order("50").is_none());
        assert_eq!(e.store().order("60").unwrap().price, 82.);
    }
}

#[test]
fn a_take_profit_the_lookup_does_not_know_is_amended_from_the_open_orders() {
    let row = row(50, TAKE_PROFIT, 120.);
    let mut e = resting(&row);
    let actions = amend(&mut e, Some(122.));
    let actions = unknown_then(&mut e, &actions, &[row]);
    let cancel = assert_cancels(&actions, 50);
    let place = assert_places(&answer(&mut e, &cancel, SUCCESS), "tp", 122.);
    let actions = answer(&mut e, &place, WAITING);
    assert!(failure(&actions).is_none(), "{actions:?}");
    assert!(requests(&actions, "write").is_empty(), "one replacement");
}

/// The list can be stale: a cancel that finds no such order must not place a second one.
#[test]
fn a_listed_order_the_cancel_cannot_find_is_never_replaced() {
    let row = row(50, TAKE_PROFIT, 120.);
    let mut e = resting(&row);
    let actions = amend(&mut e, Some(122.));
    let actions = unknown_then(&mut e, &actions, &[row]);
    let cancel = assert_cancels(&actions, 50);
    let actions = answer(&mut e, &cancel, MISSED);
    assert!(requests(&actions, "write").is_empty(), "{actions:?}");
    let error = failure(&actions).expect("refused");
    // The engine leaves a planned write its rows' outcomes; every row says not sent.
    assert_eq!(error.outcome, None);
    let error_json = serde_json::to_value(&error).unwrap();
    for row in error_json["elements"].as_array().unwrap() {
        assert_eq!(row["status"], "notSent", "{error_json}");
    }
    assert!(error.message.contains("the order is no longer open"));
    assert!(e.store().order("50").is_none());
}

/// A cancel whose outcome is unknown ends the amend: nothing is retried or placed.
#[test]
fn an_unconfirmed_cancel_of_a_listed_order_sends_nothing_more() {
    let row = row(50, TAKE_PROFIT, 120.);
    let mut e = resting(&row);
    let actions = amend(&mut e, Some(122.));
    let actions = unknown_then(&mut e, &actions, &[row]);
    let cancel = assert_cancels(&actions, 50);
    reply(&mut e, &cancel, 502, "bad gateway");
    let actions = run(&mut e);
    assert!(requests(&actions, "write").is_empty(), "{actions:?}");
    let error = failure(&actions).expect("reported");
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
}

#[test]
fn a_stop_in_neither_read_twice_is_reported_as_no_longer_open() {
    let mut e = resting(&row(50, "Stop Market", 80.));
    let actions = amend(&mut e, Some(82.));
    let actions = unknown_then(&mut e, &actions, &[]);
    assert!(failure(&actions).is_none(), "asked once more first");
    let actions = unknown_then(&mut e, &actions, &[]);
    assert_not_sent(
        &actions,
        "the order is no longer open (it may have filled or been cancelled)",
    );
}

#[test]
fn a_stop_listed_on_the_second_look_is_amended() {
    let row = row(50, "Stop Market", 80.);
    let mut e = resting(&row);
    let actions = amend(&mut e, Some(82.));
    let actions = unknown_then(&mut e, &actions, &[]);
    let actions = unknown_then(&mut e, &actions, &[row]);
    assert_places(&actions, "sl", 82.);
}

/// Another session moved it: same client ID, new oid. That row is the one replaced.
#[test]
fn an_order_resting_under_a_new_oid_is_amended_there() {
    let (mut e, socket) = resting_on(&row(50, "Stop Market", 80.));
    let actions = amend(&mut e, Some(82.));
    let actions = unknown_then(&mut e, &actions, &[row(51, "Stop Market", 78.)]);
    assert!(e.store().order("50").is_none());
    let actions = new_stop_listed(&mut e, socket, &actions, 60, 82.);
    let cancel = assert_cancels(&actions, 51);
    assert!(done(&answer(&mut e, &cancel, SUCCESS)));
    assert!(e.store().order("51").is_none());

    let mut e = resting(&row(50, TAKE_PROFIT, 120.));
    let actions = amend(&mut e, Some(122.));
    let actions = unknown_then(&mut e, &actions, &[row(51, TAKE_PROFIT, 118.)]);
    let cancel = assert_cancels(&actions, 51);
    assert!(e.store().order("50").is_none());
    assert_places(&answer(&mut e, &cancel, SUCCESS), "tp", 122.);
}

#[test]
fn a_moved_order_that_is_not_the_same_order_is_left_alone() {
    let mut other_side = row(51, "Stop Market", 80.);
    other_side["side"] = json!("B");
    let mut sized = row(51, "Stop Market", 80.);
    sized["origSz"] = json!("1");
    sized["sz"] = json!("1");
    let moved = row(51, "Stop Market", 78.);
    for (price, rows) in [
        (Some(82.), vec![other_side]),
        (Some(82.), vec![sized]),
        // Two rows share its client ID.
        (Some(82.), vec![moved.clone(), row(52, "Stop Market", 78.)]),
        // No new price was asked for, so the old one must not come back.
        (None, vec![moved]),
    ] {
        let mut e = resting(&row(50, "Stop Market", 80.));
        let actions = amend(&mut e, price);
        let actions = unknown_then(&mut e, &actions, &rows);
        assert_not_sent(&actions, "changed elsewhere");
        assert!(e.store().order("50").is_some());
    }
}

/// The list also shows a leg's entry, which the lookup never could.
#[test]
fn a_leg_the_list_shows_under_an_entry_is_refused() {
    let leg = row(50, "Stop Market", 80.);
    let mut entry = row(40, "Limit", 0.);
    entry["children"] = json!([leg]);
    let mut e = resting(&leg);
    let actions = amend(&mut e, Some(82.));
    let actions = unknown_then(&mut e, &actions, &[entry, leg]);
    assert!(requests(&actions, "write").is_empty(), "{actions:?}");
    assert_eq!(failure(&actions).unwrap().outcome, Some(Outcome::NotSent));
}

#[test]
fn an_unreadable_list_changes_nothing() {
    let mut e = resting(&row(50, "Stop Market", 80.));
    let actions = amend(&mut e, Some(82.));
    reply(&mut e, &one(&actions, "orderStatus"), 200, UNKNOWN);
    let list = one(&run(&mut e), "frontendOpenOrders");
    reply(&mut e, &list, 200, "{}");
    assert_not_sent(&run(&mut e), "unreadable");
}

/// TEAL-1185: the listed row also says what a plain limit has filled, so an edit never buys
/// it again. A new total means nothing against an order another session already resized.
#[test]
fn a_partly_filled_limit_is_sized_by_its_open_row() {
    let limit = |oid: u64, total: &str, open: &str| {
        json!({"coin":"BTC","oid":oid,"cloid":CLOID,"side":"B","limitPx":"90","origSz":total,
            "sz":open,"reduceOnly":false,"orderType":"Limit","tif":"Gtc","isTrigger":false,
            "timestamp":1,"triggerCondition":"","triggerPx":"0","isPositionTpsl":false,
            "children":[]})
    };
    for (listed, amount, sent) in [
        (limit(50, "1", "0.4"), None, Some((50, "0.4"))),
        (limit(50, "1", "0.4"), Some(0.9), Some((50, "0.3"))),
        (limit(50, "1", "0.4"), Some(0.6), None),
        (limit(51, "0.4", "0.4"), None, Some((51, "0.4"))),
        (limit(51, "0.4", "0.4"), Some(0.9), None),
    ] {
        answer_listing_by_hand();
        let (mut e, socket) = ready("disabled");
        let subscribe = Command::SubscribeOrderBook {
            symbol: "BTC-PERP".into(),
        };
        e.handle(1900., Event::Command(subscribe));
        prepared_now(&mut e);
        let side = |px: &str| json!({"px":px,"sz":"1","n":1});
        let quote = json!({"channel":"bbo","data":{"coin":"BTC","time":1900,
            "bbo":[side("99"), side("101")]}});
        message(&mut e, socket, 1901., &quote.to_string());
        let known = json!({"channel":"orderUpdates","data":[
            {"order":limit(50, "1", "1"),"status":"open"}]});
        message(&mut e, socket, 1902., &known.to_string());
        prepared_now(&mut e);
        let command = Command::AmendOrder {
            command: 9,
            id: "50".into(),
            price: Some(89.),
            amount,
        };
        e.handle(now(&e), Event::Command(command));
        let actions = run(&mut e);
        let actions = unknown_then(&mut e, &actions, &[listed]);
        match sent {
            Some((oid, size)) => {
                let action = body(&one(&actions, "write"))["action"].clone();
                assert_eq!(action["type"], "batchModify");
                assert_eq!(action["modifies"][0]["oid"], oid);
                assert_eq!(action["modifies"][0]["order"]["s"], size);
            }
            None => assert_not_sent(&actions, "Hyperliquid amendment not sent"),
        }
    }
}
