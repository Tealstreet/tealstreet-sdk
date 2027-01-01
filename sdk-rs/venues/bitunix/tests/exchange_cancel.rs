//! TEAL-1190: Bitunix names no cancel reason. Frames are its `order` channel as read live
//! 2026-12-24, moved onto the fixture market.
mod support;
use safe_cex_engine::exchange_cancel::EXCHANGE_CANCEL;
use safe_cex_engine::{Action, Command, Event, LogEvent, Notice, Value};
use support::*;

const AT_ONCE: &str = "2026-12-24T16:39:03.368036000Z";
const LATER: &str = "2026-12-24T16:39:03.468036000Z";

fn row(event: &str, tif: &str, status: &str, mtime: &str, filled: &str, more: &str) -> String {
    format!(
        r#"{{"ch":"order","data":{{"event":"{event}","symbol":"BTCUSDT","orderId":"77","side":"Buy","effect":"{tif}","type":"Limit","qty":"131","price":"90000","mtime":"{mtime}","orderStatus":"{status}","averagePrice":"90000","dealAmount":"{filled}","clientId":"c-77"{more}}}}}"#
    )
}

fn created(tif: &str, more: &str) -> (TestEngine, safe_cex_engine::SocketId) {
    let (mut e, s) = startup();
    let created = "2026-12-24T16:39:03.367735000Z";
    event(&mut e, s, &row("CREATE", tif, "NEW", created, "0", more));
    assert!(e.store().order("77").is_some());
    e.drain_actions().for_each(drop);
    (e, s)
}

fn told(e: &mut TestEngine) -> Vec<LogEvent> {
    e.drain_actions()
        .filter_map(|action| match action {
            Action::Notice(Notice::Event(event)) if event.code == "order.rejected" => Some(event),
            _ => None,
        })
        .collect()
}

fn ended(tif: &str, status: &str, at: &str, filled: &str, more: &str) -> Vec<LogEvent> {
    let (mut e, s) = created(tif, more);
    let close = row("CLOSE", tif, status, at, filled, more);
    event(&mut e, s, &close);
    event(&mut e, s, &close);
    told(&mut e)
}

fn reason(event: &LogEvent) -> Option<&Value> {
    event
        .fields
        .iter()
        .find(|(key, _)| *key == EXCHANGE_CANCEL)
        .map(|(_, value)| value)
}

#[test]
fn a_post_only_closed_as_it_was_created_is_told_once_as_a_likely_cause() {
    let events = ended("POST_ONLY", "CANCELED", AT_ONCE, "0", "");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(reason(&events[0]), Some(&"postOnlyInferred".into()));
    assert!(events[0].message.contains("probably"));
}

#[test]
fn a_cancel_that_could_be_anyones_is_silent() {
    assert!(ended("POST_ONLY", "CANCELED", LATER, "0", "").is_empty());
    for tif in ["GTC", "IOC", "FOK"] {
        assert!(ended(tif, "CANCELED", AT_ONCE, "0", "").is_empty(), "{tif}");
    }
    assert!(ended("GTC", "FILLED", AT_ONCE, "131", "").is_empty());
}

#[test]
fn bitunixs_own_cancel_is_told_unless_the_order_was_meant_to_end() {
    let events = ended("GTC", "SYSTEM_CANCELED", LATER, "31", "");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(reason(&events[0]), Some(&"other".into()));
    let filled = |name| events[0].fields.iter().find(|(key, _)| *key == name);
    assert_eq!(filled("filled").unwrap().1, 31.0.into());
    assert_eq!(filled("remaining").unwrap().1, 100.0.into());
    assert!(ended("IOC", "SYSTEM_CANCELED", LATER, "31", "").is_empty());
    let reduce = r#","reductionOnly":true"#;
    assert!(ended("GTC", "SYSTEM_CANCELED", LATER, "0", reduce).is_empty());
}

#[test]
fn an_order_cancelled_from_here_is_silent() {
    let (mut e, s) = created("GTC", "");
    e.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 5,
            ids: vec!["77".into()],
        }),
    );
    let write = requests(&mut e).remove(0);
    reply(
        &mut e,
        write.id,
        r#"{"code":0,"data":{"successList":[{"orderId":"77"}],"failureList":[]}}"#,
    );
    event(
        &mut e,
        s,
        &row("CLOSE", "GTC", "SYSTEM_CANCELED", LATER, "0", ""),
    );
    assert!(told(&mut e).is_empty());
}

#[test]
fn a_wrong_computer_clock_changes_nothing() {
    let at_once = 1798130343368.;
    // This computer two minutes fast, then two minutes slow.
    for offset in [120_000., -120_000.] {
        let (mut e, socket) = created("POST_ONLY", "");
        // Unanswered, the time jump below would reconnect the socket.
        event(&mut e, socket, r#"{"op":"login","data":{"result":true}}"#);
        let close = row("CLOSE", "POST_ONLY", "CANCELED", AT_ONCE, "0", "");
        // The second is a replay.
        for _ in 0..2 {
            let text = close.as_str();
            e.handle(at_once + offset, Event::WsMessage { socket, text });
        }
        assert_eq!(told(&mut e).len(), 1, "{offset}");
    }
}

#[test]
fn a_close_replayed_after_a_later_open_orders_read_is_silent() {
    let (mut e, socket) = startup();
    let made = "2026-12-24T16:39:03.367735000Z";
    let create = row("CREATE", "GTC", "NEW", made, "0", "");
    event(&mut e, socket, &create);
    event(&mut e, socket, r#"{"op":"login","data":{"result":true}}"#);
    let close = row("CLOSE", "GTC", "SYSTEM_CANCELED", LATER, "0", "");
    event(&mut e, socket, &close);
    let mut tell = 0;
    let mut timers = vec![];
    for action in e.drain_actions() {
        match action {
            Action::Notice(Notice::Event(event)) if event.code == "order.rejected" => tell += 1,
            // The open-orders read the CREATE asked for.
            Action::SetTimer {
                timer,
                at_ms: 1100.,
            } => timers.push(timer),
            _ => {}
        }
    }
    assert_eq!(tell, 1);
    // Past the five minutes a finished order is remembered; the read then forgets it.
    let at = 400_000.;
    let mut reads = 0;
    for timer in timers {
        e.handle(at, Event::TimerFired { timer });
        for request in safe_cex_engine::test_support::prepared_actions(&mut e, at) {
            if let Action::Http(request) = request
                && request.url.ends_with("get_pending_orders")
            {
                reads += 1;
                let body = r#"{"code":0,"data":{"orderList":[],"total":"0"}}"#;
                let response = safe_cex_engine::Response {
                    status: 200,
                    headers: "",
                    body,
                };
                e.handle(
                    at,
                    Event::HttpResponse {
                        request: request.id,
                        response,
                    },
                );
            }
        }
    }
    assert!(reads > 0);
    assert!(e.store().order("77").is_none());
    let text = close.as_str();
    e.handle(at, Event::WsMessage { socket, text });
    assert!(told(&mut e).is_empty());
}
