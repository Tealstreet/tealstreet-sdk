//! TEAL-1559: Bitunix's first private message about a new order leaves out its stop loss price, and an
//! edit that does not name the stop takes it off. Messages as Bitunix sent them on 2027-01-01, with
//! made-up values.
mod support;
use safe_cex_engine::model::*;
use safe_cex_engine::test_support::prepared_now;
use safe_cex_engine::{Action, Command, Event, HttpRequest, Notice, Outcome, SocketId, VenueError};
use support::{TPSL_SIZED, TestEngine, startup};

/// Long enough after a message for Bitunix's list to have what it told of.
const SETTLED: f64 = 500.0;
fn now(e: &TestEngine) -> f64 {
    safe_cex_engine::test_support::dispatch_now(e)
}
fn requests(e: &mut TestEngine) -> Vec<HttpRequest> {
    let sent = prepared_now(e).into_iter().filter_map(|a| match a {
        Action::Http(request) => Some(request),
        _ => None,
    });
    sent.collect()
}
fn event(e: &mut TestEngine, socket: SocketId, text: &str) {
    e.handle(now(e), Event::WsMessage { socket, text });
}
fn reply(e: &mut TestEngine, request: safe_cex_engine::RequestId, body: &str) {
    answer_after(e, 0.0, request, body);
}
fn answer_after(e: &mut TestEngine, ms: f64, request: safe_cex_engine::RequestId, body: &str) {
    let response = safe_cex_engine::Response {
        status: 200,
        headers: "",
        body,
    };
    e.handle(now(e) + ms, Event::HttpResponse { request, response });
}

const ENTRY: &str = "fresh";

/// A new order's first message. `hints` are the fields Bitunix adds for the legs it has.
fn created(client: &str, hints: &str) -> String {
    format!(
        r#"{{"ch":"order","data":{{"event":"CREATE","symbol":"BTCUSDT","orderId":"{ENTRY}","positionType":"CROSS","positionMode":"HEDGE","side":"Buy","effect":"GTC","type":"Limit","qty":"3","price":"90","ctime":"1970-01-01T00:00:00.100Z","mtime":"1970-01-01T00:00:00.100Z","leverage":"5","orderStatus":"NEW","fee":"0","averagePrice":"0","dealAmount":"0","clientId":"{client}"{hints}}}}}"#
    )
}
const STOP_ONLY: &str = r#","tpOrderType":"Market","slStopType":"Last""#;
const BOTH: &str =
    r#","tpStopType":"Last","tpPrice":"120","tpOrderType":"Market","slStopType":"Last""#;

/// The list of open orders, which does name them.
fn listed(tp: Option<&str>, sl: Option<&str>) -> String {
    let kind = |leg: Option<&str>, kind: &str| leg.map(|_| kind.to_owned());
    serde_json::json!({"code":0,"msg":"Success","data":{"total":"1","orderList":[{
        "orderId":ENTRY,"symbol":"BTCUSDT","qty":"3","tradeQty":"0","positionMode":"HEDGE","price":"90",
        "side":"BUY","orderType":"LIMIT","effect":"GTC","clientId":"elsewhere","reduceOnly":false,"status":"NEW",
        "tpPrice":tp,"tpStopType":kind(tp,"LAST_PRICE"),"tpOrderType":kind(tp,"MARKET"),
        "slPrice":sl,"slStopType":kind(sl,"LAST_PRICE"),"slOrderType":kind(sl,"MARKET"),
        "ctime":100,"mtime":100}]}})
    .to_string()
}

fn with_entry(hints: &str) -> TestEngine {
    with_entry_on(hints).0
}

fn with_entry_on(hints: &str) -> (TestEngine, SocketId) {
    let (mut e, socket) = startup();
    event(&mut e, socket, &created("elsewhere", hints));
    prepared_now(&mut e);
    (e, socket)
}

fn edit(e: &mut TestEngine, id: &str, price: Option<f64>, amount: Option<f64>) {
    edit_after(e, SETTLED, id, price, amount);
}

fn edit_after(e: &mut TestEngine, ms: f64, id: &str, price: Option<f64>, amount: Option<f64>) {
    e.handle(
        now(e) + ms,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: id.into(),
            price,
            amount,
        }),
    );
}

fn read_of_entry(e: &mut TestEngine) -> HttpRequest {
    let mut sent = requests(e);
    assert_eq!(sent.len(), 1, "{sent:?}");
    let read = sent.remove(0);
    assert!(
        read.url.contains("/get_pending_orders?") && read.url.contains(&format!("orderId={ENTRY}")),
        "the entry is read before anything is changed: {}",
        read.url
    );
    assert!(read.timeout_ms.is_some_and(|ms| ms <= 2_000));
    read
}

fn body(request: &HttpRequest) -> serde_json::Value {
    serde_json::from_str(request.body.as_deref().unwrap()).unwrap()
}

fn refusal(e: &mut TestEngine) -> VenueError {
    let actions = prepared_now(e);
    assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
    actions
        .into_iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 7, error }) => Some(error),
            _ => None,
        })
        .expect("refused")
}

#[test]
fn an_edit_right_after_the_first_message_keeps_the_stop() {
    for (price, amount) in [(Some(91.0), None), (None, Some(2.0))] {
        for (hints, tp) in [(STOP_ONLY, None), (BOTH, Some("120"))] {
            let mut e = with_entry(hints);
            edit(&mut e, ENTRY, price, amount);
            let read = read_of_entry(&mut e);
            reply(&mut e, read.id, &listed(tp, Some("80")));
            let write = requests(&mut e).remove(0);
            assert!(write.url.ends_with("/modify_order"), "{}", write.url);
            let sent = body(&write);
            assert_eq!(sent["slPrice"], "80", "{sent}");
            assert_eq!(sent["slStopType"], "LAST_PRICE", "{sent}");
            assert_eq!(sent["tpPrice"].as_str(), tp, "{sent}");
            let stop = e
                .store()
                .order("fresh__sl")
                .expect("the stop is listed now");
            assert_eq!(stop.price, 80.0);
        }
    }
}

/// The message names a stop it gives no price for: an answer without one is no proof that it is gone.
#[test]
fn an_edit_is_refused_while_the_stop_cannot_be_read() {
    let empty = r#"{"code":0,"msg":"Success","data":{"total":"0","orderList":[]}}"#;
    let failed = r#"{"code":10006,"msg":"Too many requests"}"#;
    for answer in [listed(None, None).as_str(), empty, failed] {
        let mut e = with_entry(STOP_ONLY);
        edit(&mut e, ENTRY, Some(91.0), None);
        let read = read_of_entry(&mut e);
        reply(&mut e, read.id, answer);
        let error = refusal(&mut e);
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
        assert!(
            error.message.contains("stop loss") && error.message.contains("wasn’t changed"),
            "{}",
            error.message
        );
        assert_eq!(e.store().order(ENTRY).unwrap().status, OrderStatus::Open);
    }
    let mut e = with_entry(STOP_ONLY);
    edit(&mut e, ENTRY, Some(91.0), None);
    let request = read_of_entry(&mut e).id;
    let at = now(&e) + 2_100.0;
    e.handle(
        at,
        Event::HttpFailed {
            request,
            error: "timed out",
        },
    );
    assert_eq!(refusal(&mut e).outcome, Some(Outcome::NotSent));
}

#[test]
fn an_order_that_has_no_legs_is_edited_after_the_read() {
    let mut e = with_entry("");
    edit(&mut e, ENTRY, Some(91.0), None);
    let read = read_of_entry(&mut e);
    reply(&mut e, read.id, &listed(None, None));
    let sent = body(&requests(&mut e).remove(0));
    assert_eq!(sent["price"], "91");
    assert!(sent.get("slPrice").is_none() && sent.get("tpPrice").is_none());
}

#[test]
fn cancelling_the_take_profit_at_once_places_the_entry_again_with_its_stop() {
    let mut e = with_entry(BOTH);
    assert!(e.store().order("fresh__tp").is_some());
    let at = now(&e) + SETTLED;
    e.handle(
        at,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["fresh__tp".into()],
        }),
    );
    let read = read_of_entry(&mut e);
    reply(&mut e, read.id, &listed(Some("120"), Some("80")));
    let cancel = requests(&mut e).remove(0);
    assert!(cancel.url.ends_with("/cancel_orders"));
    reply(
        &mut e,
        cancel.id,
        r#"{"code":0,"data":{"successList":[{"orderId":"fresh"}],"failureList":[]}}"#,
    );
    let detail = requests(&mut e).remove(0);
    reply(
        &mut e,
        detail.id,
        r#"{"code":0,"data":{"orderId":"fresh","symbol":"BTCUSDT","status":"CANCELED","qty":"3","tradeQty":"0"}}"#,
    );
    let placed = body(&requests(&mut e).remove(0));
    assert_eq!(placed["slPrice"], "80", "{placed}");
    assert!(placed.get("tpPrice").is_none(), "{placed}");
}

/// A cancel of the entry itself takes everything along and waits for nothing.
#[test]
fn cancelling_the_entry_needs_no_read() {
    let mut e = with_entry(STOP_ONLY);
    let at = now(&e) + SETTLED;
    e.handle(
        at,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec![ENTRY.into()],
        }),
    );
    assert!(requests(&mut e)[0].url.ends_with("/cancel_orders"));
}

/// An entry this engine placed itself, and its client ID. Nothing has reported on it yet.
fn placed_here(stop: Option<f64>, target: Option<f64>) -> (TestEngine, SocketId, String) {
    let (mut e, socket) = startup();
    let mut order = serde_json::json!({"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.002,
        "price":90500,"reduceOnly":false});
    for (leg, price) in [("stopLoss", stop), ("takeProfit", target)] {
        if let Some(price) = price {
            order[leg] = price.into();
        }
    }
    let at = now(&e) + SETTLED;
    e.handle(
        at,
        Event::Command(Command::PlaceOrders {
            command: 6,
            orders: vec![serde_json::from_value(order).unwrap()],
        }),
    );
    let actions = prepared_now(&mut e);
    let place = (actions.iter())
        .find_map(|a| match a {
            Action::Http(request) => Some(request.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{actions:?}"));
    assert!(place.url.ends_with("/place_order"), "{}", place.url);
    let client = body(&place)["clientId"].as_str().unwrap().to_owned();
    reply(&mut e, place.id, r#"{"code":0,"data":{"orderId":"fresh"}}"#);
    (e, socket, client)
}

fn created_here(e: &mut TestEngine, socket: SocketId, client: &str, hints: &str) {
    let message = created(client, hints)
        .replace(r#""qty":"3""#, r#""qty":"0.002""#)
        .replace(r#""price":"90""#, r#""price":"90500""#);
    event(e, socket, &message);
    prepared_now(e);
}

/// The edit reads the entry first, is answered with these legs, and sends exactly them.
fn edit_sends_what_is_listed(e: &mut TestEngine, tp: Option<&str>, sl: Option<&str>) {
    edit(e, ENTRY, Some(90_700.0), None);
    let read = read_of_entry(e);
    reply(e, read.id, &listed(tp, sl));
    let sent = body(&requests(e).remove(0));
    assert_eq!(sent["tpPrice"].as_str(), tp, "{sent}");
    assert_eq!(sent["slPrice"].as_str(), sl, "{sent}");
}

/// What this engine placed it knows itself: listed from the first message on, and edited at once.
#[test]
fn an_order_of_our_own_keeps_its_stop_without_a_read() {
    let (mut e, socket, client) = placed_here(Some(80_000.0), None);
    created_here(&mut e, socket, &client, STOP_ONLY);
    let stop = e.store().order("fresh__sl").expect("listed at once");
    assert_eq!((stop.price, stop.amount), (80_000.0, 0.002));
    edit(&mut e, ENTRY, Some(90_600.0), None);
    let write = requests(&mut e).remove(0);
    assert!(write.url.ends_with("/modify_order"), "{}", write.url);
    assert_eq!(body(&write)["slPrice"], "80000");
}

const TARGET_HERE: &str =
    r#","tpStopType":"Last","tpPrice":"120000","tpOrderType":"Market","slOrderType":"Market""#;
const BOTH_HERE: &str =
    r#","tpStopType":"Last","tpPrice":"120000","tpOrderType":"Market","slStopType":"Last""#;

/// Should a change made outside this engine repeat the create message.
#[test]
fn a_stop_removed_from_outside_is_not_brought_back_from_our_placement() {
    let (mut e, socket, client) = placed_here(Some(80_000.0), Some(120_000.0));
    created_here(&mut e, socket, &client, BOTH_HERE);
    assert_eq!(e.store().order("fresh__sl").unwrap().price, 80_000.0);
    for _ in 0..2 {
        created_here(&mut e, socket, &client, TARGET_HERE);
    }
    edit_sends_what_is_listed(&mut e, Some("120000"), None);
    assert!(e.store().order("fresh__sl").is_none());
}

#[test]
fn a_stop_moved_from_outside_is_not_moved_back_to_our_placement() {
    let (mut e, socket, client) = placed_here(Some(80_000.0), Some(120_000.0));
    created_here(&mut e, socket, &client, BOTH_HERE);
    created_here(&mut e, socket, &client, TARGET_HERE);
    for _ in 0..2 {
        created_here(&mut e, socket, &client, BOTH_HERE);
    }
    edit_sends_what_is_listed(&mut e, Some("120000"), Some("82000"));
}

/// The message names the stop's type and not its price, so the entry has a stop we don't know.
#[test]
fn a_leg_added_from_outside_is_read_before_an_edit() {
    let target = r#","tpStopType":"Last","tpOrderType":"Market","slOrderType":"Market""#;
    for (hints, tp, sl) in [
        (STOP_ONLY, None, Some("80000")),
        (target, Some("120000"), None),
    ] {
        let (mut e, socket, client) = placed_here(None, None);
        created_here(&mut e, socket, &client, "");
        created_here(&mut e, socket, &client, hints);
        edit_sends_what_is_listed(&mut e, tp, sl);
    }
    // The same once a read has shown that it had none.
    let (mut e, socket) = with_entry_on("");
    edit(&mut e, ENTRY, Some(91.0), None);
    let read = read_of_entry(&mut e);
    reply(&mut e, read.id, &listed(None, None));
    let write = requests(&mut e).remove(0);
    reply(&mut e, write.id, EDITED);
    prepared_now(&mut e);
    event(&mut e, socket, &created("elsewhere", STOP_ONLY));
    prepared_now(&mut e);
    edit(&mut e, ENTRY, Some(92.0), None);
    let read = read_of_entry(&mut e);
    reply(&mut e, read.id, &listed(None, Some("80")));
    assert_eq!(body(&requests(&mut e).remove(0))["slPrice"], "80");
}

const EDITED: &str = r#"{"code":0,"data":{"orderId":"fresh"}}"#;

/// An entry whose legs are known, after an edit of its price that changed none of them.
fn with_known_legs(tp: Option<&str>) -> (TestEngine, SocketId) {
    let (mut e, socket) = with_entry_on(if tp.is_some() { BOTH } else { STOP_ONLY });
    edit(&mut e, ENTRY, Some(91.0), None);
    let read = read_of_entry(&mut e);
    reply(&mut e, read.id, &listed(tp, Some("80")));
    let write = requests(&mut e).remove(0);
    reply(&mut e, write.id, EDITED);
    prepared_now(&mut e);
    (e, socket)
}

/// Bitunix has the new stop as soon as it accepts the edit: the next edit must not send the earlier one.
#[test]
fn an_edit_after_an_accepted_one_sends_the_new_stop() {
    let (mut e, _) = with_known_legs(Some("120"));
    edit(&mut e, "fresh__sl", Some(82.0), None);
    let write = requests(&mut e).remove(0);
    assert_eq!(body(&write)["slPrice"], "82");
    reply(&mut e, write.id, EDITED);
    prepared_now(&mut e);
    assert_eq!(e.store().order("fresh__sl").unwrap().price, 82.0);
    edit(&mut e, ENTRY, Some(92.0), None);
    let sent = body(&requests(&mut e).remove(0));
    assert_eq!(sent["slPrice"], "82", "{sent}");
    assert_eq!(sent["tpPrice"], "120", "{sent}");
}

/// The same for a take profit and stop loss of their own, which share one order.
#[test]
fn an_edit_of_the_take_profit_sends_the_stop_edited_before_it() {
    let (mut e, socket) = startup();
    event(&mut e, socket, TPSL_SIZED);
    prepared_now(&mut e);
    for (leg, price) in [("sl", 100_100.0), ("tp", 89_000.0)] {
        edit(
            &mut e,
            &format!("protect__position-1__{leg}"),
            Some(price),
            None,
        );
        let actions = prepared_now(&mut e);
        let write = (actions.iter())
            .find_map(|a| match a {
                Action::Http(request) => Some(request.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{leg}: {actions:?}"));
        assert!(write.url.ends_with("/tpsl/modify_order"), "{}", write.url);
        assert_eq!(body(&write)["slPrice"], "100100");
        reply(
            &mut e,
            write.id,
            r#"{"code":0,"data":{"orderId":"protect"}}"#,
        );
        prepared_now(&mut e);
    }
}

#[test]
fn a_refused_edit_leaves_the_stop_as_it_was() {
    let (mut e, _) = with_known_legs(None);
    edit(&mut e, "fresh__sl", Some(82.0), None);
    let write = requests(&mut e).remove(0);
    reply(
        &mut e,
        write.id,
        r#"{"code":10002,"msg":"Parameter error"}"#,
    );
    prepared_now(&mut e);
    assert_eq!(e.store().order("fresh__sl").unwrap().price, 80.0);
    edit(&mut e, ENTRY, Some(92.0), None);
    assert_eq!(body(&requests(&mut e).remove(0))["slPrice"], "80");
}

/// The new order's message can come again. It never has the stop's price, only its type while there is one.
#[test]
fn a_repeated_first_message_is_read_before_an_edit() {
    let (mut e, socket) = with_known_legs(None);
    event(&mut e, socket, &created("elsewhere", STOP_ONLY));
    prepared_now(&mut e);
    edit(&mut e, ENTRY, Some(92.0), None);
    // The stop may have been moved, and nothing else would say so.
    let read = read_of_entry(&mut e);
    reply(&mut e, read.id, &listed(None, Some("82")));
    assert_eq!(body(&requests(&mut e).remove(0))["slPrice"], "82");

    for (id, price) in [(ENTRY, 92.0), ("fresh__tp", 121.0)] {
        let (mut e, socket) = with_known_legs(Some("120"));
        let take_profit_only =
            r#","tpStopType":"Last","tpPrice":"120","tpOrderType":"Market","slOrderType":"Market""#;
        event(&mut e, socket, &created("elsewhere", take_profit_only));
        prepared_now(&mut e);
        edit(&mut e, id, Some(price), None);
        let read = read_of_entry(&mut e);
        reply(&mut e, read.id, &listed(Some("120"), None));
        let sent = body(&requests(&mut e).remove(0));
        assert!(sent.get("slPrice").is_none(), "the stop is gone: {sent}");
        assert!(sent["tpPrice"].is_string(), "{sent}");
        assert!(e.store().order("fresh__sl").is_none());
    }
    // A cancel of the other leg reads once too, then goes ahead.
    let (mut e, socket) = with_known_legs(Some("120"));
    event(
        &mut e,
        socket,
        &created("elsewhere", BOTH.split(r#","slStopType""#).next().unwrap()),
    );
    prepared_now(&mut e);
    let at = now(&e) + SETTLED;
    e.handle(
        at,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["fresh__tp".into()],
        }),
    );
    let read = read_of_entry(&mut e);
    reply(&mut e, read.id, &listed(Some("120"), None));
    let next = requests(&mut e).remove(0);
    assert!(!next.url.contains("/get_pending_orders"), "{}", next.url);
}

/// What Bitunix sends for a change made outside this engine, and for our own edits: an UPDATE that never has a
/// leg's price. While the order has any leg it names both types. As sent on 2027-01-01, with made-up values.
fn changed(e: &mut TestEngine, socket: SocketId, filled: &str, has_leg: bool) {
    let legs = if has_leg {
        r#","tpStopType":"Last","tpOrderType":"Market","slStopType":"Last""#
    } else {
        ""
    };
    let message = format!(
        r#"{{"ch":"order","data":{{"event":"UPDATE","symbol":"BTCUSDT","orderId":"{ENTRY}","positionType":"CROSS","positionMode":"HEDGE","side":"Buy","effect":"GTC","type":"Limit","qty":"3","price":"91","ctime":"1970-01-01T00:00:00.100Z","mtime":"1970-01-01T00:00:00.200Z","leverage":"5","orderStatus":"NEW","fee":"0","averagePrice":"91","dealAmount":"{filled}","clientId":"elsewhere"{legs}}}}}"#
    );
    event(e, socket, &message);
    prepared_now(e);
}

#[test]
fn a_change_from_outside_is_read_before_the_next_edit() {
    // (legs before, has one after, what the list then shows)
    for (before, has_leg, tp, sl) in [
        (None, true, None, Some("82")),              // added beside none
        (Some("80"), true, None, Some("82")),        // moved
        (Some("80"), false, None, None),             // removed
        (Some("80"), true, Some("120"), Some("80")), // a take profit added beside it
    ] {
        let (mut e, socket) = with_entry_on(if before.is_some() { STOP_ONLY } else { "" });
        edit(&mut e, ENTRY, Some(91.0), None);
        let read = read_of_entry(&mut e);
        reply(&mut e, read.id, &listed(None, before));
        let write = requests(&mut e).remove(0);
        reply(&mut e, write.id, EDITED);
        prepared_now(&mut e);
        changed(&mut e, socket, "0", has_leg);
        edit(&mut e, ENTRY, Some(92.0), None);
        let read = read_of_entry(&mut e);
        reply(&mut e, read.id, &listed(tp, sl));
        let sent = body(&requests(&mut e).remove(0));
        assert_eq!(sent["tpPrice"].as_str(), tp, "{sent}");
        assert_eq!(sent["slPrice"].as_str(), sl, "{sent}");
    }
}

/// The message says that there is a leg: a list that shows none is behind, and nothing is sent on its word.
#[test]
fn an_edit_is_refused_while_the_list_lacks_the_leg_an_update_told_of() {
    let (mut e, socket) = with_known_legs(None);
    changed(&mut e, socket, "0", true);
    edit(&mut e, ENTRY, Some(92.0), None);
    let read = read_of_entry(&mut e);
    reply(&mut e, read.id, &listed(None, None));
    assert_eq!(refusal(&mut e).outcome, Some(Outcome::NotSent));
}

/// A fill's message looks the same, and a change from outside may be in it.
#[test]
fn an_edit_after_a_fill_reads_the_legs_first() {
    let (mut e, socket) = with_known_legs(None);
    changed(&mut e, socket, "1", true);
    edit(&mut e, ENTRY, Some(92.0), None);
    let read = read_of_entry(&mut e);
    reply(&mut e, read.id, &listed(None, Some("82")));
    assert_eq!(body(&requests(&mut e).remove(0))["slPrice"], "82");
}

/// A change of an order without legs costs no read.
#[test]
fn an_order_without_legs_needs_no_read() {
    let (mut e, socket) = with_entry_on("");
    edit(&mut e, ENTRY, Some(91.0), None);
    let read = read_of_entry(&mut e);
    reply(&mut e, read.id, &listed(None, None));
    let write = requests(&mut e).remove(0);
    reply(&mut e, write.id, EDITED);
    prepared_now(&mut e);
    changed(&mut e, socket, "0", false);
    edit(&mut e, ENTRY, Some(92.0), None);
    assert!(requests(&mut e)[0].url.ends_with("/modify_order"));
}

/// Lets the command's own wait run out and returns the read it then sends. Nothing went out before.
fn read_again(e: &mut TestEngine) -> HttpRequest {
    let actions = prepared_now(e);
    assert!(
        !actions.iter().any(|a| matches!(a, Action::Http(_))),
        "{actions:?}"
    );
    let (timer, at) = (actions.iter())
        .filter_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
            _ => None,
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .expect("it waits for the list");
    assert!(at - now(e) <= 400.0, "{at}");
    e.handle(at, Event::TimerFired { timer });
    read_of_entry(e)
}

/// Bitunix's list is behind for a moment: right after a change it can still show the legs as they were.
#[test]
fn a_list_that_may_be_behind_is_asked_again() {
    // (an accepted edit of ours first, has a leg after, the list at first, the list then)
    for (ours, has_leg, old, new) in [
        (true, true, Some("80"), Some("82")), // our own edit of the stop
        (false, true, Some("80"), Some("82")), // moved from outside
        (false, false, Some("80"), None),     // removed from outside
    ] {
        let (mut e, socket) = with_known_legs(None);
        if ours {
            edit(&mut e, "fresh__sl", Some(82.0), None);
            let write = requests(&mut e).remove(0);
            reply(&mut e, write.id, EDITED);
            prepared_now(&mut e);
        }
        changed(&mut e, socket, "0", has_leg);
        edit_after(&mut e, 50.0, ENTRY, Some(92.0), None);
        let early = read_of_entry(&mut e);
        answer_after(&mut e, 100.0, early.id, &listed(None, old));
        let read = read_again(&mut e);
        answer_after(&mut e, 100.0, read.id, &listed(None, new));
        let sent = body(&requests(&mut e).remove(0));
        assert_eq!(sent["slPrice"].as_str(), new, "{sent}");
    }
    // With a second leg just added, the list at first shows only the one it had.
    let (mut e, socket) = with_known_legs(None);
    changed(&mut e, socket, "0", true);
    edit_after(&mut e, 50.0, ENTRY, Some(92.0), None);
    let early = read_of_entry(&mut e);
    answer_after(&mut e, 100.0, early.id, &listed(None, Some("80")));
    let read = read_again(&mut e);
    reply(&mut e, read.id, &listed(Some("120"), Some("80")));
    let sent = body(&requests(&mut e).remove(0));
    assert_eq!(
        (&sent["tpPrice"], &sent["slPrice"]),
        (&"120".into(), &"80".into())
    );
}

/// A change told of while the read is under way makes its answer old. The command waits 2 s in all.
#[test]
fn a_change_during_the_read_is_read_too_and_the_wait_has_an_end() {
    let (mut e, socket) = with_known_legs(None);
    changed(&mut e, socket, "0", true);
    edit(&mut e, ENTRY, Some(92.0), None);
    let read = read_of_entry(&mut e);
    changed(&mut e, socket, "0", true);
    answer_after(&mut e, 100.0, read.id, &listed(None, Some("80")));
    let read = read_again(&mut e);
    answer_after(&mut e, 100.0, read.id, &listed(None, Some("82")));
    assert_eq!(body(&requests(&mut e).remove(0))["slPrice"], "82");

    let (mut e, socket) = with_known_legs(None);
    changed(&mut e, socket, "0", true);
    edit(&mut e, ENTRY, Some(92.0), None);
    let started = now(&e);
    let mut read = read_of_entry(&mut e);
    while now(&e) - started < 1_300.0 {
        changed(&mut e, socket, "0", true);
        answer_after(&mut e, 200.0, read.id, &listed(None, Some("80")));
        read = read_again(&mut e);
    }
    let left = 2_000.0 - (now(&e) - started);
    assert!(f64::from(read.timeout_ms.unwrap()) <= left, "{read:?}");
    changed(&mut e, socket, "0", true);
    answer_after(&mut e, left - 100.0, read.id, &listed(None, Some("80")));
    assert_eq!(refusal(&mut e).outcome, Some(Outcome::NotSent));
}

/// The account's own list may be behind as well: one asked for right after a change proves nothing.
#[test]
fn a_list_asked_for_right_after_a_change_does_not_settle_the_legs() {
    for (gap, reads) in [(100.0, true), (600.0, false)] {
        let (mut e, socket) = startup();
        event(&mut e, socket, &created("elsewhere", STOP_ONLY));
        let (timer, at) = (prepared_now(&mut e).iter())
            .find_map(|a| match a {
                Action::SetTimer { timer, at_ms } if *at_ms == now(&e) + 1_000.0 => {
                    Some((*timer, *at_ms))
                }
                _ => None,
            })
            .expect("a list is due");
        let message = created("elsewhere", STOP_ONLY).replace("CREATE", "UPDATE");
        e.handle(
            at - gap,
            Event::WsMessage {
                socket,
                text: &message,
            },
        );
        prepared_now(&mut e);
        e.handle(at, Event::TimerFired { timer });
        let list = (requests(&mut e).into_iter())
            .find(|r| r.url.contains("/trade/get_pending_orders"))
            .expect("the list");
        reply(&mut e, list.id, &listed(None, Some("80")));
        prepared_now(&mut e);
        assert_eq!(e.store().order("fresh__sl").unwrap().price, 80.0);
        edit(&mut e, ENTRY, Some(92.0), None);
        let first = requests(&mut e).remove(0);
        assert_eq!(first.url.contains("orderId="), reads, "{}", first.url);
    }
}

/// A change of another entry meanwhile, or an edit of ours there, does not make an early answer a good one.
#[test]
fn another_entrys_change_does_not_make_an_early_answer_count() {
    for ours in [false, true] {
        let (mut e, socket) = with_known_legs(Some("120"));
        let other = |message: String| message.replace(ENTRY, "other").replace("elsewhere", "b");
        event(&mut e, socket, &other(created("elsewhere", STOP_ONLY)));
        prepared_now(&mut e);
        let change = Command::AmendOrder {
            command: 8,
            id: "other".into(),
            price: Some(91.0),
            amount: None,
        };
        let at = now(&e) + SETTLED;
        e.handle(at, Event::Command(change));
        let read = requests(&mut e).remove(0);
        reply(&mut e, read.id, &other(listed(None, Some("80"))));
        let others_edit = requests(&mut e).remove(0);
        assert!(others_edit.url.ends_with("/modify_order"));
        if !ours {
            reply(&mut e, others_edit.id, &other(EDITED.into()));
            prepared_now(&mut e);
        }

        // A stop is added to the first entry, and the read for its edit goes out too early to have it.
        changed(&mut e, socket, "0", true);
        edit_after(&mut e, 50.0, ENTRY, Some(92.0), None);
        let early = read_of_entry(&mut e);
        let at = now(&e) + SETTLED;
        if ours {
            let response = safe_cex_engine::Response {
                status: 200,
                headers: "",
                body: &other(EDITED.into()),
            };
            let request = others_edit.id;
            e.handle(at, Event::HttpResponse { request, response });
        } else {
            let text = other(created("elsewhere", STOP_ONLY)).replace("CREATE", "UPDATE");
            e.handle(
                at,
                Event::WsMessage {
                    socket,
                    text: &text,
                },
            );
        }
        prepared_now(&mut e);
        answer_after(&mut e, 10.0, early.id, &listed(Some("120"), None));
        let read = read_of_entry(&mut e);
        reply(&mut e, read.id, &listed(Some("120"), Some("80")));
        let sent = body(&requests(&mut e).remove(0));
        assert_eq!(sent["slPrice"], "80", "{sent}");
    }
}

/// The same on the account's own list: asked for right after one entry's change, and answered only after
/// another entry has changed as well, it still says nothing about the first one's legs.
#[test]
fn another_entrys_change_does_not_make_an_early_account_list_count() {
    let (mut e, socket) = startup();
    event(&mut e, socket, &created("elsewhere", STOP_ONLY));
    let (timer, at) = (prepared_now(&mut e).iter())
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == now(&e) + 1_000.0 => {
                Some((*timer, *at_ms))
            }
            _ => None,
        })
        .expect("a list is due");
    let update = created("elsewhere", STOP_ONLY).replace("CREATE", "UPDATE");
    let other = |message: &str| message.replace(ENTRY, "other").replace("elsewhere", "b");
    let told = |e: &mut TestEngine, at: f64, text: &str| {
        e.handle(at, Event::WsMessage { socket, text });
        prepared_now(e);
    };
    told(&mut e, at - 100.0, &update);
    e.handle(at, Event::TimerFired { timer });
    let list = (requests(&mut e).into_iter())
        .find(|r| r.url.contains("/trade/get_pending_orders"))
        .expect("the list");
    told(&mut e, at + 400.0, &other(&created("elsewhere", STOP_ONLY)));
    told(&mut e, at + 500.0, &other(&update));
    reply(&mut e, list.id, &listed(None, Some("80")));
    prepared_now(&mut e);
    assert_eq!(e.store().order("fresh__sl").unwrap().price, 80.0);

    edit(&mut e, ENTRY, Some(92.0), None);
    let read = read_of_entry(&mut e);
    reply(&mut e, read.id, &listed(None, Some("82")));
    assert_eq!(body(&requests(&mut e).remove(0))["slPrice"], "82");
}
