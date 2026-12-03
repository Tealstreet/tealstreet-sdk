//! TEAL-249: a trailing stop is edited in place, never cancelled and placed again.
//! Live (2026-12-03, PERP_BTC_USDT): `PUT /v3/algo/order/{id}` with `callbackValue`
//! and `quantity` answers `EDIT_SENT` and keeps the id; the high-water mark survives
//! the edit; refused values answer 400 and leave the stop working.
mod support;
use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::{
    Action, Command, ErrorKind, Event, HttpRequest, Method, Notice, Outcome, Response, SocketId,
    VenueError,
};
use safe_cex_venue_woo::{Options, Woo};
use support::*;

const INFO: &str = r#"{"success":true,"data":{"accountMode":"FUTURES","positionMode":"ONE_WAY","freeCollateral":"900","totalCollateral":"1000","totalAccountValue":"1000"}}"#;
const POS: &str = r#"{"success":true,"data":{"positions":[{"symbol":"PERP_BTC_USDT","holding":0.02,"averageOpenPrice":60000,"leverage":10,"marginMode":"CROSS","estLiqPrice":50000}]}}"#;
const NO_ORDERS: &str =
    r#"{"success":true,"meta":{"total":0,"records_per_page":100,"current_page":1},"rows":[]}"#;
/// Trails 1000 under a 60000 high: its stop shows at 59000.
const TRAILING: &str = r#"{"success":true,"data":{"meta":{"total":1,"records_per_page":100,"current_page":1},"rows":[{"symbol":"PERP_BTC_USDT","algoOrderId":500,"rootAlgoOrderId":500,"algoType":"TRAILING_STOP","algoStatus":"NEW","side":"SELL","type":"MARKET","quantity":0.02,"totalExecutedQuantity":0,"reduceOnly":true,"triggerPriceType":"MARKET_PRICE","callbackValue":1000,"extremePrice":60000}]}}"#;
const EDIT_SENT: &str =
    r#"{"success":true,"data":{"status":"EDIT_SENT"},"timestamp":1796273371113}"#;

fn loaded() -> (TestEngine, SocketId) {
    let (mut e, socket, algo) = loading();
    response(&mut e, &algo, 45.0, TRAILING);
    e.drain_actions().for_each(drop);
    assert_eq!(e.store().order("500").unwrap().price, 59000.0);
    (e, socket)
}

/// Booted with the stream open and the post-open re-read's algo page left in flight.
/// The startup snapshot began before the stream opened, so the engine reads again;
/// only that read's marks are current enough to edit from (TEAL-249).
fn loading() -> (TestEngine, SocketId, HttpRequest) {
    let mut e = safe_cex_engine::test_support::seeded_engine(Woo::new(Options {
        key: Some("replay-key".into()),
        secret: Some("replay-secret".into()),
        application_id: Some("app".into()),
        ..Default::default()
    }));
    e.start(0.0);
    let r = prepared_seed_requests(&mut e, 0.0).remove(0);
    response(&mut e, &r, 10.0, MARKETS);
    let mut actions = prepared_seed_actions(&mut e, 10.0);
    let ticker = http(&actions, "/public/futures");
    response(&mut e, &ticker, 20.0, TICKERS);
    actions.extend(e.drain_actions());
    let socket = actions
        .iter()
        .find_map(|a| match a {
            Action::WsConnect { socket, url, .. } if url.contains("/private/") => Some(*socket),
            _ => None,
        })
        .unwrap();
    e.handle(20.25, Event::WsOpened { socket });
    ws(&mut e, socket, 20.5, r#"{"event":"auth","success":true}"#);
    actions.extend(released_actions(&mut e, 20.5));
    let info = http(&actions, "/v3/accountinfo");
    response(&mut e, &info, 30.0, INFO);
    actions.extend(e.drain_actions());
    let mut again: Vec<Action> = vec![];
    for (path, body) in [
        ("/v3/positions", POS),
        ("/v1/orders?", NO_ORDERS),
        ("/v3/algo/orders?", TRAILING),
    ] {
        let r = http(&actions, path);
        response(&mut e, &r, 40.0, body);
        let drained: Vec<Action> = e.drain_actions().collect();
        again.extend(drained.iter().cloned());
        actions.extend(drained);
    }
    for (path, body) in [("/v3/positions", POS), ("/v1/orders?", NO_ORDERS)] {
        if let Some(r) = again.iter().rev().find_map(|a| match a {
            Action::Http(r) if r.url.contains(path) => Some(r.clone()),
            _ => None,
        }) {
            response(&mut e, &r, 42.0, body);
            again.extend(e.drain_actions());
        }
    }
    let algo = http(&again, "/v3/algo/orders?");
    (e, socket, algo)
}

fn http(actions: &[Action], path: &str) -> HttpRequest {
    actions
        .iter()
        .rev()
        .find_map(|a| match a {
            Action::Http(r) if r.url.contains(path) => Some(r.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing {path}"))
}

fn amend(e: &mut TestEngine, now: f64, price: Option<f64>, amount: Option<f64>) -> Vec<Action> {
    e.handle(
        now,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: "500".into(),
            price,
            amount,
        }),
    );
    released_actions(e, now)
}

fn writes(actions: &[Action]) -> Vec<&HttpRequest> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Http(r) if r.method != Method::Get => Some(r),
            _ => None,
        })
        .collect()
}

fn outcome(actions: &[Action]) -> Result<String, VenueError> {
    actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandDone { command: 7, result }) => Some(Ok(result.clone())),
            Action::Notice(Notice::CommandFailed { command: 7, error }) => Some(Err(error.clone())),
            _ => None,
        })
        .expect("command settled")
}

fn reply(e: &mut TestEngine, r: &HttpRequest, now: f64, status: u16, body: &str) -> Vec<Action> {
    e.handle(
        now,
        Event::HttpResponse {
            request: r.id,
            response: Response {
                status,
                headers: "",
                body,
            },
        },
    );
    released_actions(e, now)
}

#[test]
fn a_price_move_edits_the_callback_from_the_high_water_mark_in_place() {
    let (mut e, _) = loaded();
    let a = amend(&mut e, 100.0, Some(59200.0), None);
    let sent = writes(&a);
    assert_eq!(sent.len(), 1, "one edit and no cancel: {sent:?}");
    assert_eq!(sent[0].method, Method::Put);
    assert!(sent[0].url.ends_with("/v3/algo/order/500"));
    assert_eq!(
        sent[0].body.as_deref(),
        Some(r#"{"callbackValue":"800","quantity":"0.02"}"#)
    );
    let a = reply(&mut e, sent[0], 110.0, 200, EDIT_SENT);
    assert_eq!(outcome(&a).unwrap(), r#"["500"]"#);
    assert!(writes(&a).is_empty());
    assert_eq!(e.store().order("500").unwrap().status, OrderStatus::Open);
}

#[test]
fn the_callback_follows_the_latest_reported_high_water_mark() {
    let (mut e, socket) = loaded();
    ws(
        &mut e,
        socket,
        50.0,
        r#"{"topic":"algoexecutionreportv2","data":{"symbol":"PERP_BTC_USDT","algoOrderId":500,"algoType":"TRAILING_STOP","algoStatus":"REPLACED","side":"SELL","quantity":0.02,"extremePrice":60500,"callbackValue":1000}}"#,
    );
    e.drain_actions().for_each(drop);
    assert_eq!(e.store().order("500").unwrap().price, 59500.0);
    let a = amend(&mut e, 100.0, Some(59200.0), None);
    assert_eq!(
        writes(&a)[0].body.as_deref(),
        Some(r#"{"callbackValue":"1300","quantity":"0.02"}"#)
    );
}

#[test]
fn a_size_only_edit_keeps_the_callback_and_covers_the_whole_position() {
    let (mut e, _) = loaded();
    let a = amend(&mut e, 100.0, None, Some(0.01));
    let sent = writes(&a);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].url.ends_with("/v3/algo/order/500"));
    assert_eq!(sent[0].body.as_deref(), Some(r#"{"quantity":"0.02"}"#));
}

/// Bodies captured live; each left the trailing stop working with its old callback.
#[test]
fn captured_refusals_are_rejected_and_the_stop_keeps_working() {
    for (body, kind) in [
        (
            r#"{"success":false,"code":-1000,"errorCode":317065,"message":"Trailing value needs to be greater than 0 and less than 58762."}"#,
            ErrorKind::Rejected,
        ),
        (
            r#"{"success":false,"code":-1000,"errorCode":317074,"message":"Trailing value does not meet the precision requirement."}"#,
            ErrorKind::Rejected,
        ),
        (
            r#"{"success":false,"code":-1005,"errorCode":317067,"message":"Switching between trailing rate and trailing value is not supported when editing trailing stop orders."}"#,
            ErrorKind::Rejected,
        ),
    ] {
        let (mut e, _) = loaded();
        let a = amend(&mut e, 100.0, Some(59200.0), None);
        let a = reply(&mut e, writes(&a)[0], 110.0, 400, body);
        let error = outcome(&a).unwrap_err();
        assert_eq!(error.outcome, Some(Outcome::Rejected), "{body}");
        assert_eq!(error.kind, Some(kind), "{body}");
        assert!(writes(&a).is_empty(), "nothing else is sent: {body}");
        let order = e.store().order("500").unwrap();
        assert_eq!(order.status, OrderStatus::Open);
        assert_eq!(order.price, 59000.0);
    }
}

#[test]
fn an_unclear_edit_answer_is_unknown_and_never_resent() {
    let (mut e, _) = loaded();
    let a = amend(&mut e, 100.0, Some(59200.0), None);
    let a = reply(&mut e, writes(&a)[0], 110.0, 502, "bad gateway");
    assert_eq!(outcome(&a).unwrap_err().outcome, Some(Outcome::Unknown));
    assert!(writes(&a).is_empty());
    assert_eq!(e.store().order("500").unwrap().status, OrderStatus::Open);
}

#[test]
fn a_price_on_the_wrong_side_of_the_high_water_mark_is_refused_before_sending() {
    let (mut e, _) = loaded();
    let a = amend(&mut e, 100.0, Some(60000.0), None);
    assert!(writes(&a).is_empty());
    assert_eq!(outcome(&a).unwrap_err().outcome, Some(Outcome::NotSent));
}

#[test]
fn an_unknown_high_water_mark_is_refused_before_sending() {
    let (mut e, _) = loaded();
    let mut copy = e.store().order("500").unwrap().clone();
    copy.id = "501".into();
    copy.parent_id = Some("501".into());
    e.store_mut().set_orders(vec![copy]);
    e.handle(
        100.0,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: "501".into(),
            price: Some(59200.0),
            amount: None,
        }),
    );
    let a = released_actions(&mut e, 100.0);
    assert!(writes(&a).is_empty());
    assert_eq!(outcome(&a).unwrap_err().outcome, Some(Outcome::NotSent));
}

#[test]
fn a_trailing_edit_without_a_closing_position_is_refused_before_sending() {
    let (mut e, _) = loaded();
    e.store_mut().set_positions(vec![]);
    let a = amend(&mut e, 100.0, Some(59200.0), None);
    assert!(writes(&a).is_empty());
    assert_eq!(outcome(&a).unwrap_err().outcome, Some(Outcome::NotSent));
}

#[test]
fn a_mark_reported_before_the_stream_dropped_is_refused_before_sending() {
    let (mut e, socket) = loaded();
    e.handle(50.0, Event::WsClosed { socket, code: 1006 });
    e.drain_actions().for_each(drop);
    let a = amend(&mut e, 100.0, Some(59200.0), None);
    assert!(writes(&a).is_empty(), "no edit from an unproven mark");
    assert_eq!(outcome(&a).unwrap_err().outcome, Some(Outcome::NotSent));
}

#[test]
fn a_report_without_a_mark_clears_the_old_one() {
    let (mut e, socket) = loaded();
    ws(
        &mut e,
        socket,
        50.0,
        r#"{"topic":"algoexecutionreportv2","data":{"symbol":"PERP_BTC_USDT","algoOrderId":500,"algoType":"TRAILING_STOP","algoStatus":"REPLACED","side":"SELL","quantity":0.02,"callbackValue":1000}}"#,
    );
    e.drain_actions().for_each(drop);
    let a = amend(&mut e, 100.0, Some(59200.0), None);
    assert!(writes(&a).is_empty(), "no edit from a carried-over mark");
    assert_eq!(outcome(&a).unwrap_err().outcome, Some(Outcome::NotSent));
}

#[test]
fn an_edit_answer_without_edit_sent_is_unknown_and_never_resent() {
    for body in [
        r#"{"success":true}"#,
        r#"{"success":true,"data":{}}"#,
        r#"{"success":true,"data":{"status":"PENDING"}}"#,
    ] {
        let (mut e, _) = loaded();
        let a = amend(&mut e, 100.0, Some(59200.0), None);
        let a = reply(&mut e, writes(&a)[0], 110.0, 200, body);
        assert_eq!(
            outcome(&a).unwrap_err().outcome,
            Some(Outcome::Unknown),
            "{body}"
        );
        assert!(writes(&a).is_empty(), "nothing is resent: {body}");
    }
}

#[test]
fn a_mark_from_a_snapshot_sent_before_a_reconnect_is_refused_before_sending() {
    let (mut e, socket, algo) = loading();
    e.handle(41.0, Event::WsClosed { socket, code: 1006 });
    let mut seen: Vec<Action> = e.drain_actions().collect();
    let mut reopened = None;
    for _ in 0..4 {
        reopened = seen.iter().find_map(|a| match a {
            Action::WsConnect { socket, url, .. } if url.contains("/private/") => Some(*socket),
            _ => None,
        });
        if reopened.is_some() {
            break;
        }
        let Some((timer, at)) = seen.iter().find_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
            _ => None,
        }) else {
            break;
        };
        e.handle(at, Event::TimerFired { timer });
        seen = e.drain_actions().collect();
    }
    let reopened = reopened.expect("the private stream reconnects");
    e.handle(60.0, Event::WsOpened { socket: reopened });
    ws(&mut e, reopened, 60.5, r#"{"event":"auth","success":true}"#);
    e.drain_actions().for_each(drop);
    // The snapshot sent before the drop lands after the reconnect.
    response(&mut e, &algo, 70.0, TRAILING);
    e.drain_actions().for_each(drop);
    assert_eq!(e.store().order("500").unwrap().price, 59000.0);
    let a = amend(&mut e, 100.0, Some(59200.0), None);
    assert!(writes(&a).is_empty(), "no edit from a pre-reconnect mark");
    assert_eq!(outcome(&a).unwrap_err().outcome, Some(Outcome::NotSent));
}
