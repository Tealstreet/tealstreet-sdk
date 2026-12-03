//! TEAL-249: a trailing stop is edited in place, never cancelled and placed again.
//! Live (2026-12-03, PERP_BTC_USDT): `PUT /v3/algo/order/{id}` with `callbackValue`
//! and `quantity` answers `EDIT_SENT` and keeps the id; the high-water mark survives
//! the edit; refused values answer 400 and leave the stop working. A price edit reads
//! the stop first and measures its callback from the mark WOO reports then.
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
/// The stop as `GET /v3/algo/order/500` reports it, with the given high-water mark.
fn read_body(extreme: &str) -> String {
    format!(
        r#"{{"success":true,"data":{{"algoOrderId":500,"algoType":"TRAILING_STOP","algoStatus":"NEW","side":"SELL","triggerPriceType":"MARKET_PRICE","quantity":0.02,"callbackValue":1000,"extremePrice":{extreme}}}}}"#
    )
}
const EDIT_SENT: &str =
    r#"{"success":true,"data":{"status":"EDIT_SENT"},"timestamp":1796273371113}"#;

fn loaded() -> (TestEngine, SocketId) {
    let (e, socket) = loaded_with(POS, TRAILING);
    assert_eq!(e.store().order("500").unwrap().price, 59000.0);
    (e, socket)
}

/// Seeds the account with `positions` and the `algo` orders.
fn loaded_with(positions: &str, algo: &str) -> (TestEngine, SocketId) {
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
    for (path, body) in [
        ("/v3/positions", positions),
        ("/v1/orders?", NO_ORDERS),
        ("/v3/algo/orders?", algo),
    ] {
        let r = http(&actions, path);
        response(&mut e, &r, 40.0, body);
        actions.extend(e.drain_actions());
    }
    (e, socket)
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

/// The price edit's fresh read of the stop.
fn stop_read(actions: &[Action]) -> HttpRequest {
    let read = http(actions, "/v3/algo/order/500");
    assert_eq!(read.method, Method::Get, "the price edit reads first");
    read
}

/// Amends the stop's price and answers its read with `extreme`.
fn price_edit(e: &mut TestEngine, price: f64, extreme: &str) -> Vec<Action> {
    let a = amend(e, 100.0, Some(price), None);
    assert!(writes(&a).is_empty(), "nothing is written before the read");
    let read = stop_read(&a);
    reply(e, &read, 105.0, 200, &read_body(extreme))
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
    let a = price_edit(&mut e, 59200.0, "60000");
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
fn the_callback_is_measured_from_the_mark_woo_reports_at_the_edit() {
    // The stored row still says 60000; WOO's read says the high is now 60500.
    let (mut e, _) = loaded();
    e.store_mut().update_ticker("BTCUSDT", |t| t.last = 60300.0);
    let a = price_edit(&mut e, 59200.0, "60500");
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
        let a = price_edit(&mut e, 59200.0, "60000");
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
    let a = price_edit(&mut e, 59200.0, "60000");
    let a = reply(&mut e, writes(&a)[0], 110.0, 502, "bad gateway");
    assert_eq!(outcome(&a).unwrap_err().outcome, Some(Outcome::Unknown));
    assert!(writes(&a).is_empty());
    assert_eq!(e.store().order("500").unwrap().status, OrderStatus::Open);
}

#[test]
fn a_price_on_the_wrong_side_of_the_high_water_mark_is_refused_before_sending() {
    let (mut e, _) = loaded();
    let a = price_edit(&mut e, 60000.0, "60000");
    assert!(writes(&a).is_empty());
    assert_eq!(outcome(&a).unwrap_err().outcome, Some(Outcome::NotSent));
}

/// Claude's review on #4039 at d5216b4f: a mark behind the market would put the
/// trigger past it, so the stop would fire at once while reporting success.
#[test]
fn a_mark_behind_the_market_is_refused_before_sending() {
    let (mut e, _) = loaded();
    e.store_mut().update_ticker("BTCUSDT", |t| t.last = 60300.0);
    let a = price_edit(&mut e, 59900.0, "60000");
    assert!(writes(&a).is_empty(), "no edit from a stale mark");
    let error = outcome(&a).unwrap_err();
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(
        error.message.contains("cancel and re-place"),
        "{}",
        error.message
    );
}

#[test]
fn a_read_that_fails_or_omits_the_mark_is_refused_before_sending() {
    for (status, body) in [
        (502, "bad gateway".to_owned()),
        (
            200,
            r#"{"success":false,"code":-1000,"message":"busy"}"#.to_owned(),
        ),
        (200, read_body("null")),
        (200, read_body("0")),
        (200, r#"{"success":true}"#.to_owned()),
    ] {
        let (mut e, _) = loaded();
        let a = amend(&mut e, 100.0, Some(59200.0), None);
        let read = stop_read(&a);
        let a = reply(&mut e, &read, 105.0, status, &body);
        assert!(
            writes(&a).is_empty(),
            "no edit without a fresh mark: {body}"
        );
        assert_eq!(
            outcome(&a).unwrap_err().outcome,
            Some(Outcome::NotSent),
            "{body}"
        );
        assert_eq!(e.store().order("500").unwrap().status, OrderStatus::Open);
    }
}

#[test]
fn an_unanswered_read_is_refused_before_sending() {
    let (mut e, _) = loaded();
    let a = amend(&mut e, 100.0, Some(59200.0), None);
    let read = stop_read(&a);
    e.handle(
        105.0,
        Event::HttpFailed {
            request: read.id,
            error: "timeout",
        },
    );
    let a = released_actions(&mut e, 105.0);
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
fn an_edit_answer_without_edit_sent_is_unknown_and_never_resent() {
    for body in [
        r#"{"success":true}"#,
        r#"{"success":true,"data":{}}"#,
        r#"{"success":true,"data":{"status":"PENDING"}}"#,
    ] {
        let (mut e, _) = loaded();
        let a = price_edit(&mut e, 59200.0, "60000");
        let a = reply(&mut e, writes(&a)[0], 110.0, 200, body);
        assert_eq!(
            outcome(&a).unwrap_err().outcome,
            Some(Outcome::Unknown),
            "{body}"
        );
        assert!(writes(&a).is_empty(), "nothing is resent: {body}");
    }
}

/// CodeRabbit on #4039 at e1e38dd6: a read without a working status proves nothing.
#[test]
fn a_read_without_a_working_status_is_refused_before_sending() {
    for status in ["", r#""algoStatus":"CANCELLED","#] {
        let (mut e, _) = loaded();
        let a = amend(&mut e, 100.0, Some(59200.0), None);
        let read = stop_read(&a);
        let body = read_body("60000").replace(r#""algoStatus":"NEW","#, status);
        let a = reply(&mut e, &read, 105.0, 200, &body);
        assert!(writes(&a).is_empty(), "{body}");
        assert_eq!(
            outcome(&a).unwrap_err().outcome,
            Some(Outcome::NotSent),
            "{body}"
        );
    }
}

/// CodeRabbit on #4039 at e1e38dd6: a trigger already through the market would fire at once.
#[test]
fn a_trigger_through_the_market_is_refused_before_sending() {
    let (mut e, _) = loaded();
    e.store_mut().update_ticker("BTCUSDT", |t| t.last = 59000.0);
    let a = price_edit(&mut e, 59200.0, "60000");
    assert!(writes(&a).is_empty());
    let error = outcome(&a).unwrap_err();
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(
        error.message.contains("trigger at once"),
        "{}",
        error.message
    );
}

/// Codex on #4039 at dee380c4: the callback rounds to the tick, so a requested
/// trigger clear of the market can still land on it; the rounded trigger is guarded.
#[test]
fn a_rounded_callback_that_lands_on_the_market_is_refused_before_sending() {
    let (mut e, _) = loaded();
    e.store_mut()
        .update_ticker("BTCUSDT", |t| t.last = 60000.04);
    let a = price_edit(&mut e, 60000.0, "60010.04");
    assert!(
        writes(&a).is_empty(),
        "callback 10.04 rounds to 10, trigger 60000.04"
    );
    let error = outcome(&a).unwrap_err();
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(
        error.message.contains("trigger at once"),
        "{}",
        error.message
    );

    let short = POS.replace("\"holding\":0.02", "\"holding\":-0.02");
    let buy = TRAILING.replace("\"side\":\"SELL\"", "\"side\":\"BUY\"");
    let (mut e, _) = loaded_with(&short, &buy);
    e.store_mut()
        .update_ticker("BTCUSDT", |t| t.last = 59999.96);
    let a = price_edit(&mut e, 60000.0, "59989.96");
    assert!(
        writes(&a).is_empty(),
        "callback 10.04 rounds to 10, trigger 59999.96"
    );
    let error = outcome(&a).unwrap_err();
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(
        error.message.contains("trigger at once"),
        "{}",
        error.message
    );
}

/// CodeRabbit on #4039 at e1e38dd6: the edit covers the position as it is after the read.
#[test]
fn the_edit_covers_the_position_as_it_stands_after_the_read() {
    let (mut e, _) = loaded();
    let a = amend(&mut e, 100.0, Some(59200.0), None);
    let read = stop_read(&a);
    let mut position = e.store().positions()[0].clone();
    position.contracts = 0.015;
    e.store_mut().set_positions(vec![position]);
    let a = reply(&mut e, &read, 105.0, 200, &read_body("60000"));
    assert_eq!(
        writes(&a)[0].body.as_deref(),
        Some(r#"{"callbackValue":"800","quantity":"0.015"}"#)
    );
}
