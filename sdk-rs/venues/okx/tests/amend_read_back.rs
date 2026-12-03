//! TEAL-226: OKX documents an amend ack's `sCode` `0` as accepted; the final result
//! arrives later in the order frame's `amendResult`. So the ack alone never moves the
//! stored row: the order is read back by id, and the row moves only if that read
//! shows the requested price and size.
//! https://www.okx.com/docs-v5/en/#order-book-trading-trade-post-amend-order
//! https://www.okx.com/docs-v5/en/#order-book-trading-algo-trading-post-amend-algo-order
#![allow(dead_code)]
mod support;
use crate::support::FixtureOptions as Options;
use crate::support::*;
use safe_cex_engine::model::{Order, OrderStatus, OrderType};
use safe_cex_engine::{Action, Command, Engine, Event, Method, Notice, Response, SocketId};
use safe_cex_venue_okx::Okx;

const LIMIT_READ: &str = "/api/v5/trade/order?instId=BTC-USDT-SWAP&ordId=123";

/// The `123` limit at venue time `updated`; `extra` is spliced into the row.
fn order(px: &str, sz: &str, filled: &str, updated: u64, extra: &str) -> String {
    let state = if filled == "0" {
        "live"
    } else {
        "partially_filled"
    };
    format!(
        r#"{{"instId":"BTC-USDT-SWAP","ordId":"123","ordType":"limit","state":"{state}","side":"buy","sz":"{sz}","accFillSz":"{filled}","px":"{px}","lever":"10","reduceOnly":"false","uTime":"{updated}"{extra}}}"#
    )
}

fn oco(tp: &str, sz: &str, updated: u64) -> String {
    format!(
        r#"{{"instId":"BTC-USDT-SWAP","algoId":"91","ordType":"oco","state":"live","side":"sell","sz":"{sz}","slTriggerPx":"36000","slOrdPx":"-1","slTriggerPxType":"last","tpTriggerPx":"{tp}","tpOrdPx":"-1","tpTriggerPxType":"last","reduceOnly":"true","uTime":"{updated}"}}"#
    )
}

fn trigger(px: &str, updated: u64) -> String {
    format!(
        r#"{{"instId":"BTC-USDT-SWAP","algoId":"88","ordType":"trigger","state":"live","side":"buy","sz":"1","triggerPx":"{px}","triggerPxType":"last","ordPx":"-1","reduceOnly":"false","uTime":"{updated}"}}"#
    )
}

/// A ready account with both private sockets logged in and an empty census.
fn live() -> (Engine<Okx>, SocketId, SocketId) {
    let (e, private, business, pending) = started();
    let mut e = e;
    answer(&mut e, pending, "", 5.0);
    (e, private, business)
}

/// Sockets logged in; the startup census still out.
fn started() -> (Engine<Okx>, SocketId, SocketId, Vec<Action>) {
    let mut e = crate::support::engine(Options {
        key: Some("test-key".into()),
        secret: Some("test-secret".into()),
        passphrase: Some("test-passphrase".into()),
        ..Options::default()
    });
    e.start(0.0);
    let a = take_http(&mut prepared(&mut e, 0.0));
    reply(&mut e, &a, &envelope(MARKET), 1.0);
    let mut initial = prepared(&mut e, 1.0);
    let a = take_http(&mut initial);
    reply(&mut e, &a, &envelope(TICKER), 2.0);
    initial.extend(prepared(&mut e, 2.0));
    let socket = |actions: &[Action], suffix: &str| {
        actions
            .iter()
            .find_map(|a| match a {
                Action::WsConnect { socket, url, .. } if url.ends_with(suffix) => Some(*socket),
                _ => None,
            })
            .unwrap()
    };
    let business = socket(&initial, "/business");
    let config = initial
        .iter()
        .find(|a| is_get(a, "/api/v5/account/config"))
        .unwrap();
    reply(
        &mut e,
        config,
        &envelope(r#"{"posMode":"net_mode","acctLv":"2"}"#),
        3.0,
    );
    let pending = prepared(&mut e, 3.0);
    let private = socket(&pending, "/private");
    for socket in [private, business] {
        e.handle(4.0, Event::WsOpened { socket });
        let _ = prepared(&mut e, 4.0);
        e.handle(
            4.0,
            Event::WsMessage {
                socket,
                text: r#"{"event":"login","code":"0","msg":""}"#,
            },
        );
        let out = prepared(&mut e, 4.0);
        for action in out {
            if let Action::SetTimer { timer, at_ms } = action
                && at_ms == 4.0
            {
                e.handle(4.0, Event::TimerFired { timer });
                let _ = prepared(&mut e, 4.0);
            }
        }
    }
    let pending = pending
        .into_iter()
        .filter(|a| matches!(a, Action::Http(_)))
        .collect();
    (e, private, business, pending)
}

/// Answers the account reads in `requests`, and any they lead to; `orders` is the census.
fn answer(e: &mut Engine<Okx>, mut requests: Vec<Action>, orders: &str, at: f64) {
    while let Some(a) = requests.pop() {
        let Action::Http(r) = &a else {
            continue;
        };
        let body = if r.url.contains("account-position-risk") {
            envelope(r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#)
        } else if r.url.contains("orders-pending") {
            envelope(orders)
        } else {
            envelope("")
        };
        reply(e, &a, &body, at);
        requests.extend(
            prepared(e, at)
                .into_iter()
                .filter(|a| matches!(a, Action::Http(_))),
        );
    }
}

fn frame(e: &mut Engine<Okx>, socket: SocketId, row: &str, now: f64) {
    let channel = if row.contains("\"algoId\"") && !row.contains("\"ordId\"") {
        "orders-algo"
    } else {
        "orders"
    };
    e.handle(
        now,
        Event::WsMessage {
            socket,
            text: &format!(r#"{{"arg":{{"channel":"{channel}"}},"data":[{row}]}}"#),
        },
    );
    let _ = prepared(e, now);
}

/// Sends an amend and returns its one write.
fn amend(
    e: &mut Engine<Okx>,
    id: &str,
    price: Option<f64>,
    amount: Option<f64>,
    now: f64,
) -> Action {
    e.handle(
        now,
        Event::Command(Command::AmendOrder {
            command: 2,
            id: id.into(),
            price,
            amount,
        }),
    );
    let out = prepared(e, now);
    out.iter()
        .find(|a| matches!(a, Action::Http(r) if r.method == Method::Post))
        .cloned()
        .unwrap_or_else(|| panic!("an amend write: {out:?}"))
}

fn answer_with(
    e: &mut Engine<Okx>,
    request: &Action,
    status: u16,
    body: &str,
    now: f64,
) -> Vec<Action> {
    let Action::Http(r) = request else {
        panic!("expected request")
    };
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
    prepared(e, now)
}

fn done(out: &[Action]) -> bool {
    out.iter()
        .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 2, .. })))
}

fn ord_ack() -> String {
    envelope(r#"{"ordId":"123","clOrdId":"","reqId":"","sCode":"0","sMsg":""}"#)
}
fn algo_ack(id: &str) -> String {
    envelope(&format!(
        r#"{{"algoId":"{id}","algoClOrdId":"","reqId":"","sCode":"0","sMsg":""}}"#
    ))
}

/// The read-back the acknowledged amend sent, among `out`.
fn read_request(out: &[Action]) -> Option<Action> {
    out.iter()
        .find(|a| {
            matches!(a, Action::Http(r) if r.method == Method::Get
                && (r.url.contains("/api/v5/trade/order?") || r.url.contains("/api/v5/trade/order-algo?")))
        })
        .cloned()
}

/// Acknowledges `write` and answers its read-back with `rows`.
fn ack_and_read(e: &mut Engine<Okx>, write: &Action, ack: &str, rows: &str, now: f64) {
    let out = answer_with(e, write, 200, ack, now);
    assert!(done(&out), "{out:?}");
    let read = read_request(&out).unwrap_or_else(|| panic!("a read-back: {out:?}"));
    answer_with(e, &read, 200, &envelope(rows), now + 0.5);
}

fn row(e: &Engine<Okx>, id: &str) -> Order {
    e.store().order(id).cloned().expect("stored row")
}

fn shape(e: &Engine<Okx>, id: &str) -> (f64, f64, OrderStatus) {
    let o = row(e, id);
    (o.price, o.amount, o.status)
}

#[test]
fn the_ack_alone_moves_nothing_and_a_confirming_read_back_moves_the_row() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "1", 1_000, ""), 5.0);
    let write = amend(&mut e, "123", Some(38500.0), Some(5.0), 6.0);
    let out = answer_with(&mut e, &write, 200, &ord_ack(), 7.0);
    assert!(done(&out), "{out:?}");
    assert_eq!(shape(&e, "123"), (38000.0, 4.0, OrderStatus::Open));
    let read = read_request(&out).expect("a read-back");
    assert!(
        matches!(&read, Action::Http(r) if r.url.ends_with(LIMIT_READ)),
        "{read:?}"
    );
    answer_with(
        &mut e,
        &read,
        200,
        &envelope(&order("38500", "5", "1", 2_000, "")),
        7.5,
    );
    let moved = row(&e, "123");
    assert_eq!((moved.price, moved.amount), (38500.0, 5.0));
    assert!((moved.remaining - 0.04).abs() < 1e-12, "{moved:?}");
}

#[test]
fn a_read_back_still_showing_the_old_price_or_size_leaves_the_row() {
    for read in [
        order("38000", "5", "1", 1_500, ""),
        order("38500", "4", "1", 1_500, ""),
    ] {
        let (mut e, private, _) = live();
        frame(&mut e, private, &order("38000", "4", "1", 1_000, ""), 5.0);
        let write = amend(&mut e, "123", Some(38500.0), Some(5.0), 6.0);
        ack_and_read(&mut e, &write, &ord_ack(), &read, 7.0);
        assert_eq!(
            shape(&e, "123"),
            (38000.0, 4.0, OrderStatus::Open),
            "{read}"
        );
    }
}

#[test]
fn a_failed_or_empty_read_back_leaves_the_row_untouched() {
    for (status, body) in [
        (500, "gateway".to_owned()),
        (
            200,
            r#"{"code":"50011","msg":"Too Many Requests","data":[]}"#.to_owned(),
        ),
        (200, envelope("")),
        (200, "not json".to_owned()),
    ] {
        let (mut e, private, _) = live();
        frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
        let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
        let out = answer_with(&mut e, &write, 200, &ord_ack(), 7.0);
        assert!(done(&out), "the command answers at the ack: {body}");
        let before = row(&e, "123");
        let read = read_request(&out).expect("a read-back");
        answer_with(&mut e, &read, status, &body, 7.5);
        assert_eq!(row(&e, "123"), before, "{body}");
    }
}

#[test]
fn a_read_back_of_an_ended_order_moves_nothing() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
    let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
    let ended = order("38500", "4", "0", 2_000, "").replace("\"live\"", "\"canceled\"");
    ack_and_read(&mut e, &write, &ord_ack(), &ended, 7.0);
    assert_eq!(shape(&e, "123"), (38000.0, 4.0, OrderStatus::Open));
}

#[test]
fn a_refused_or_foreign_ack_sends_no_read_back() {
    let refused = r#"{"code":"1","msg":"","data":[{"ordId":"123","clOrdId":"","reqId":"","sCode":"51006","sMsg":"Order price is not within the price limit"}]}"#;
    for body in [
        refused.to_owned(),
        envelope(r#"{"ordId":"999","clOrdId":"","reqId":"","sCode":"0","sMsg":""}"#),
    ] {
        let (mut e, private, _) = live();
        frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
        let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
        let out = answer_with(&mut e, &write, 200, &body, 7.0);
        assert!(read_request(&out).is_none(), "{body}: {out:?}");
        assert_eq!(row(&e, "123").price, 38000.0, "{body}");
    }
}

#[test]
fn a_frame_showing_another_edit_before_the_read_back_is_not_overwritten() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
    let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
    let out = answer_with(&mut e, &write, 200, &ord_ack(), 7.0);
    frame(&mut e, private, &order("39000", "4", "0", 3_000, ""), 7.2);
    let read = read_request(&out).expect("a read-back");
    answer_with(
        &mut e,
        &read,
        200,
        &envelope(&order("38500", "4", "0", 2_000, "")),
        7.5,
    );
    assert_eq!(row(&e, "123").price, 39000.0);
}

#[test]
fn a_newer_frame_back_at_the_planned_value_is_not_overwritten() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
    let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
    let out = answer_with(&mut e, &write, 200, &ord_ack(), 7.0);
    // An edit made elsewhere after ours put the order back at 38000.
    frame(&mut e, private, &order("38000", "4", "0", 3_000, ""), 7.2);
    let read = read_request(&out).expect("a read-back");
    answer_with(
        &mut e,
        &read,
        200,
        &envelope(&order("38500", "4", "0", 2_000, "")),
        7.5,
    );
    assert_eq!(row(&e, "123").price, 38000.0);
}

#[test]
fn a_frame_older_than_the_read_back_cannot_move_the_row_back() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
    let write = amend(&mut e, "123", Some(38500.0), Some(5.0), 6.0);
    // The read at 2000 already carries the fill made at 1500.
    ack_and_read(
        &mut e,
        &write,
        &ord_ack(),
        &order("38500", "5", "1", 2_000, ""),
        7.0,
    );
    assert_eq!(shape(&e, "123"), (38500.0, 5.0, OrderStatus::Open));
    frame(&mut e, private, &order("38000", "4", "1", 1_500, ""), 8.0);
    assert_eq!(shape(&e, "123"), (38500.0, 5.0, OrderStatus::Open));
    // A frame stamped at or after the read applies.
    frame(&mut e, private, &order("37000", "5", "1", 2_500, ""), 9.0);
    assert_eq!(row(&e, "123").price, 37000.0);
}

/// OKX reports an accepted amend that later failed in the frame's `amendResult`.
#[test]
fn a_frame_reporting_a_failed_amend_is_never_dropped() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
    let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
    ack_and_read(
        &mut e,
        &write,
        &ord_ack(),
        &order("38500", "4", "0", 2_000, ""),
        7.0,
    );
    let failed = order("38000", "4", "0", 1_500, r#","amendResult":"-1""#);
    frame(&mut e, private, &failed, 8.0);
    assert_eq!(row(&e, "123").price, 38000.0);
}

#[test]
fn an_untimed_or_terminal_frame_after_the_proof_always_lands() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
    let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
    ack_and_read(
        &mut e,
        &write,
        &ord_ack(),
        &order("38500", "4", "0", 2_000, ""),
        7.0,
    );
    frame(
        &mut e,
        private,
        &order("37500", "4", "0", 0, "").replace(r#","uTime":"0""#, ""),
        8.0,
    );
    assert_eq!(row(&e, "123").price, 37500.0);
    let canceled = order("38000", "4", "0", 1_500, "").replace("\"live\"", "\"canceled\"");
    frame(&mut e, private, &canceled, 9.0);
    assert_eq!(row(&e, "123").status, OrderStatus::Canceled);
}

#[test]
fn a_proven_trigger_amend_reads_back_its_algo() {
    let (mut e, _, business) = live();
    frame(&mut e, business, &trigger("41000", 1_000), 5.0);
    let id = e
        .store()
        .orders()
        .iter()
        .find(|o| o.id.starts_with("88"))
        .map(|o| o.id.clone())
        .expect("trigger row");
    assert_eq!(row(&e, &id).kind, OrderType::Conditional);
    let write = amend(&mut e, &id, Some(41500.0), None, 6.0);
    let out = answer_with(&mut e, &write, 200, &algo_ack("88"), 7.0);
    assert_eq!(row(&e, &id).price, 41000.0);
    let read = read_request(&out).expect("a read-back");
    assert!(
        matches!(&read, Action::Http(r) if r.url.contains("/api/v5/trade/order-algo?") && r.url.contains("algoId=88")),
        "{read:?}"
    );
    answer_with(&mut e, &read, 200, &envelope(&trigger("41500", 2_000)), 7.5);
    assert_eq!(row(&e, &id).price, 41500.0);
}

#[test]
fn a_proven_oco_leg_amend_moves_that_trigger_and_both_legs_size() {
    let (mut e, _, business) = live();
    frame(&mut e, business, &oco("42000", "2", 1_000), 5.0);
    let write = amend(&mut e, "91_tp", Some(42500.0), Some(3.0), 6.0);
    ack_and_read(
        &mut e,
        &write,
        &algo_ack("91"),
        &oco("42500", "3", 2_000),
        7.0,
    );
    let (tp, sl) = (row(&e, "91_tp"), row(&e, "91_sl"));
    assert_eq!((tp.price, tp.amount), (42500.0, 3.0));
    assert_eq!((sl.price, sl.amount), (36000.0, 3.0));
}

#[test]
fn a_census_started_before_the_proof_does_not_restore_the_pre_edit_row() {
    let (mut e, private, _, pending) = started();
    // The census running at the subscribe is read again; that second census stays out.
    let mut requests = pending;
    let mut census = Vec::new();
    while let Some(a) = requests.pop() {
        let Action::Http(r) = &a else {
            continue;
        };
        if e.store().loaded().orders && r.url.contains("orders-pending") {
            census.push(a);
            continue;
        }
        let body = if r.url.contains("account-position-risk") {
            envelope(r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#)
        } else {
            envelope("")
        };
        reply(&mut e, &a, &body, 5.0);
        requests.extend(
            prepared(&mut e, 5.0)
                .into_iter()
                .filter(|a| matches!(a, Action::Http(_))),
        );
    }
    assert!(!census.is_empty(), "a second census is out");
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.5);
    let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
    ack_and_read(
        &mut e,
        &write,
        &ord_ack(),
        &order("38500", "4", "0", 2_000, ""),
        6.5,
    );
    answer(&mut e, census, &order("38000", "4", "0", 1_000, ""), 7.5);
    assert_eq!(row(&e, "123").price, 38500.0);
}

#[test]
fn a_delayed_older_frame_cannot_hide_a_newer_one_from_the_read_back() {
    for newer in [
        order("38000", "4", "0", 3_000, ""),
        order("38000", "4", "0", 0, "").replace(r#","uTime":"0""#, ""),
    ] {
        let (mut e, private, _) = live();
        frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
        let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
        let out = answer_with(&mut e, &write, 200, &ord_ack(), 7.0);
        frame(&mut e, private, &newer, 7.1);
        frame(&mut e, private, &order("38000", "4", "0", 1_500, ""), 7.2);
        let read = read_request(&out).expect("a read-back");
        answer_with(
            &mut e,
            &read,
            200,
            &envelope(&order("38500", "4", "0", 2_000, "")),
            7.5,
        );
        assert_eq!(row(&e, "123").price, 38000.0, "{newer}");
    }
}

#[test]
fn a_frame_older_than_the_read_back_still_advances_the_fill() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
    let write = amend(&mut e, "123", Some(38500.0), Some(5.0), 6.0);
    ack_and_read(
        &mut e,
        &write,
        &ord_ack(),
        &order("38500", "5", "0", 2_000, ""),
        7.0,
    );
    frame(&mut e, private, &order("38000", "4", "2", 1_500, ""), 8.0);
    let kept = row(&e, "123");
    assert_eq!((kept.price, kept.amount), (38500.0, 5.0));
    assert!((kept.filled - 0.02).abs() < 1e-12, "{kept:?}");
    assert!((kept.remaining - 0.03).abs() < 1e-12, "{kept:?}");
    frame(&mut e, private, &order("38000", "4", "1", 1_600, ""), 9.0);
    assert!((row(&e, "123").filled - 0.02).abs() < 1e-12);
}

#[test]
fn a_read_back_older_than_an_earlier_proof_moves_nothing() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
    let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
    ack_and_read(
        &mut e,
        &write,
        &ord_ack(),
        &order("38500", "4", "0", 3_000, ""),
        7.0,
    );
    let write = amend(&mut e, "123", Some(38000.0), None, 8.0);
    ack_and_read(
        &mut e,
        &write,
        &ord_ack(),
        &order("38000", "4", "0", 1_000, ""),
        9.0,
    );
    assert_eq!(row(&e, "123").price, 38500.0);
    frame(&mut e, private, &order("38000", "4", "0", 2_000, ""), 10.0);
    assert_eq!(row(&e, "123").price, 38500.0);
}

/// CodeRabbit on #4026: a census here could answer from a replica still at the
/// first edit and leave the row behind with nothing to retry it.
#[test]
fn a_timed_read_newer_than_every_write_applies_though_its_row_moved_since_planning() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
    let first = amend(&mut e, "123", Some(38500.0), None, 6.0);
    let first_out = answer_with(&mut e, &first, 200, &ord_ack(), 6.5);
    e.handle(
        7.0,
        Event::Command(Command::AmendOrder {
            command: 3,
            id: "123".into(),
            price: Some(38600.0),
            amount: None,
        }),
    );
    let second = prepared(&mut e, 7.0)
        .into_iter()
        .find(|a| matches!(a, Action::Http(r) if r.method == Method::Post))
        .expect("the second amend");
    let second_out = answer_with(&mut e, &second, 200, &ord_ack(), 7.5);
    let first_read = read_request(&first_out).expect("first read-back");
    answer_with(
        &mut e,
        &first_read,
        200,
        &envelope(&order("38500", "4", "0", 2_000, "")),
        8.0,
    );
    assert_eq!(row(&e, "123").price, 38500.0);
    let second_read = read_request(&second_out).expect("second read-back");
    let out = answer_with(
        &mut e,
        &second_read,
        200,
        &envelope(&order("38600", "4", "0", 3_000, "")),
        9.0,
    );
    // Ordered after every write the order took, the read is the newest state there is.
    let _ = out;
    assert_eq!(row(&e, "123").price, 38600.0);
}

#[test]
fn an_older_frame_never_overwrites_a_newer_stored_row() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
    let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
    let out = answer_with(&mut e, &write, 200, &ord_ack(), 7.0);
    frame(&mut e, private, &order("39000", "4", "0", 3_000, ""), 7.1);
    frame(&mut e, private, &order("38000", "4", "0", 1_500, ""), 7.2);
    assert_eq!(row(&e, "123").price, 39000.0);
    let read = read_request(&out).expect("a read-back");
    answer_with(
        &mut e,
        &read,
        200,
        &envelope(&order("38500", "4", "0", 2_000, "")),
        7.5,
    );
    assert_eq!(row(&e, "123").price, 39000.0);
}

#[test]
fn a_read_back_the_stream_already_showed_still_fences_older_frames() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
    let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
    let out = answer_with(&mut e, &write, 200, &ord_ack(), 7.0);
    frame(&mut e, private, &order("38500", "4", "0", 2_000, ""), 7.1);
    let read = read_request(&out).expect("a read-back");
    answer_with(
        &mut e,
        &read,
        200,
        &envelope(&order("38500", "4", "0", 2_000, "")),
        7.5,
    );
    frame(&mut e, private, &order("38000", "4", "0", 1_500, ""), 8.0);
    assert_eq!(row(&e, "123").price, 38500.0);
}

#[test]
fn a_read_back_keeps_a_larger_fill_the_store_already_holds() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
    let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
    let out = answer_with(&mut e, &write, 200, &ord_ack(), 7.0);
    frame(&mut e, private, &order("38000", "4", "2", 1_500, ""), 7.1);
    let read = read_request(&out).expect("a read-back");
    answer_with(
        &mut e,
        &read,
        200,
        &envelope(&order("38500", "4", "0", 2_000, "")),
        7.5,
    );
    let moved = row(&e, "123");
    assert_eq!(moved.price, 38500.0);
    assert!((moved.filled - 0.02).abs() < 1e-12, "{moved:?}");
    assert!((moved.remaining - 0.02).abs() < 1e-12, "{moved:?}");
}

#[test]
fn a_lagging_census_cannot_undo_a_proof() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
    let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
    ack_and_read(
        &mut e,
        &write,
        &ord_ack(),
        &order("38500", "4", "0", 2_000, ""),
        7.0,
    );
    assert_eq!(row(&e, "123").price, 38500.0);
    // A later edit's read fails, so a census goes out after the proof; it answers
    // from before it.
    e.handle(
        8.0,
        Event::Command(Command::AmendOrder {
            command: 3,
            id: "123".into(),
            price: Some(38600.0),
            amount: None,
        }),
    );
    let second = prepared(&mut e, 8.0)
        .into_iter()
        .find(|a| matches!(a, Action::Http(r) if r.method == Method::Post))
        .expect("the second amend");
    let out = answer_with(&mut e, &second, 200, &ord_ack(), 8.5);
    let read = read_request(&out).expect("a read-back");
    let out = answer_with(&mut e, &read, 500, "gateway", 9.0);
    let census: Vec<Action> = out
        .into_iter()
        .filter(|a| matches!(a, Action::Http(r) if r.url.contains("orders-pending")))
        .collect();
    assert!(!census.is_empty(), "a census follows");
    answer(&mut e, census, &order("38000", "4", "0", 1_500, ""), 10.0);
    assert_eq!(row(&e, "123").price, 38500.0);
}

/// Claude on #4026: stamping the row fresh let it outrank a newer census.
#[test]
fn a_stale_frames_fill_leaves_the_row_no_fresher() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
    let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
    ack_and_read(
        &mut e,
        &write,
        &ord_ack(),
        &order("38500", "4", "0", 2_000, ""),
        7.0,
    );
    let proven = row(&e, "123").last_update;
    frame(&mut e, private, &order("38000", "4", "2", 1_500, ""), 20.0);
    let kept = row(&e, "123");
    assert_eq!((kept.price, kept.last_update), (38500.0, proven));
    assert!((kept.filled - 0.02).abs() < 1e-12, "{kept:?}");
}

#[test]
fn an_untimed_write_that_blocks_a_proof_asks_for_a_census() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
    let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
    let out = answer_with(&mut e, &write, 200, &ord_ack(), 7.0);
    frame(
        &mut e,
        private,
        &order("38000", "4", "0", 0, "").replace(r#","uTime":"0""#, ""),
        7.1,
    );
    let read = read_request(&out).expect("a read-back");
    let out = answer_with(
        &mut e,
        &read,
        200,
        &envelope(&order("38500", "4", "0", 2_000, "")),
        7.5,
    );
    assert_eq!(row(&e, "123").price, 38000.0);
    assert!(
        out.iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.contains("orders-pending"))),
        "{out:?}"
    );
}

#[test]
fn a_read_the_stream_already_showed_still_takes_its_larger_fill() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
    let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
    let out = answer_with(&mut e, &write, 200, &ord_ack(), 7.0);
    frame(&mut e, private, &order("38500", "4", "0", 1_800, ""), 7.1);
    let read = read_request(&out).expect("a read-back");
    answer_with(
        &mut e,
        &read,
        200,
        &envelope(&order("38500", "4", "2", 2_000, "")),
        7.5,
    );
    let kept = row(&e, "123");
    assert!((kept.filled - 0.02).abs() < 1e-12, "{kept:?}");
    assert!((kept.remaining - 0.02).abs() < 1e-12, "{kept:?}");
}

#[test]
fn a_stale_census_row_keeps_the_proven_row_but_advances_its_fill() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
    let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
    ack_and_read(
        &mut e,
        &write,
        &ord_ack(),
        &order("38500", "4", "0", 2_000, ""),
        7.0,
    );
    // A later edit's read fails, so a census goes out; it answers from before the proof.
    e.handle(
        8.0,
        Event::Command(Command::AmendOrder {
            command: 3,
            id: "123".into(),
            price: Some(38600.0),
            amount: None,
        }),
    );
    let second = prepared(&mut e, 8.0)
        .into_iter()
        .find(|a| matches!(a, Action::Http(r) if r.method == Method::Post))
        .expect("the second amend");
    let out = answer_with(&mut e, &second, 200, &ord_ack(), 8.5);
    let read = read_request(&out).expect("a read-back");
    let out = answer_with(&mut e, &read, 500, "gateway", 9.0);
    let census: Vec<Action> = out
        .into_iter()
        .filter(|a| matches!(a, Action::Http(r) if r.url.contains("orders-pending")))
        .collect();
    answer(&mut e, census, &order("38000", "4", "2", 1_500, ""), 10.0);
    let kept = row(&e, "123");
    assert_eq!(kept.price, 38500.0);
    assert!((kept.filled - 0.02).abs() < 1e-12, "{kept:?}");
}

#[test]
fn a_conflicting_frame_at_the_reads_own_time_keeps_the_row_and_asks_for_a_census() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
    let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
    ack_and_read(
        &mut e,
        &write,
        &ord_ack(),
        &order("38500", "4", "0", 2_000, ""),
        7.0,
    );
    e.handle(
        8.0,
        Event::WsMessage {
            socket: private,
            text: &format!(
                r#"{{"arg":{{"channel":"orders"}},"data":[{}]}}"#,
                order("38000", "4", "0", 2_000, "")
            ),
        },
    );
    let out = prepared(&mut e, 8.0);
    assert_eq!(row(&e, "123").price, 38500.0);
    assert!(
        out.iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.contains("orders-pending"))),
        "{out:?}"
    );
}

#[test]
fn a_venue_time_far_ahead_of_the_clock_never_freezes_the_row() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
    frame(
        &mut e,
        private,
        &order("38000", "4", "0", 86_400_000, ""),
        6.0,
    );
    frame(&mut e, private, &order("39000", "4", "0", 2_000, ""), 7.0);
    assert_eq!(row(&e, "123").price, 39000.0);
}

/// The `91` algo after its stop leg went: a one-leg `conditional`.
fn tp_only(tp: &str, sz: &str, updated: u64) -> String {
    format!(
        r#"{{"instId":"BTC-USDT-SWAP","algoId":"91","ordType":"conditional","state":"live","side":"sell","sz":"{sz}","slTriggerPx":"","slOrdPx":"","slTriggerPxType":"last","tpTriggerPx":"{tp}","tpOrdPx":"-1","tpTriggerPxType":"last","reduceOnly":"true","uTime":"{updated}"}}"#
    )
}

fn census_requested(out: &[Action]) -> bool {
    out.iter()
        .any(|a| matches!(a, Action::Http(r) if r.url.contains("orders-pending")))
}

#[test]
fn a_frame_at_the_stored_time_lacking_a_stored_leg_keeps_it_and_asks_for_a_census() {
    let (mut e, _, business) = live();
    frame(&mut e, business, &oco("42000", "2", 1_000), 5.0);
    e.handle(
        6.0,
        Event::WsMessage {
            socket: business,
            text: &format!(
                r#"{{"arg":{{"channel":"orders-algo"}},"data":[{}]}}"#,
                tp_only("42000", "2", 1_000)
            ),
        },
    );
    let out = prepared(&mut e, 6.0);
    assert!(e.store().order("91_sl").is_some());
    assert!(census_requested(&out), "{out:?}");
}

#[test]
fn a_read_at_the_stored_time_lacking_a_stored_leg_asks_for_a_census() {
    let (mut e, _, business) = live();
    frame(&mut e, business, &oco("42000", "2", 1_000), 5.0);
    let write = amend(&mut e, "91_tp", Some(42500.0), None, 6.0);
    let out = answer_with(&mut e, &write, 200, &algo_ack("91"), 6.5);
    let read = read_request(&out).expect("a read-back");
    // The stream shows the edit first, then the read at its own time lacks the stop.
    frame(&mut e, business, &oco("42500", "2", 2_000), 7.0);
    let out = answer_with(
        &mut e,
        &read,
        200,
        &envelope(&tp_only("42500", "2", 2_000)),
        7.5,
    );
    assert!(e.store().order("91_sl").is_some());
    assert!(census_requested(&out), "{out:?}");
}

/// The `91` oco with both legs at the given levels.
fn oco_at(sl: &str, tp: &str, updated: u64) -> String {
    oco(tp, "2", updated).replace(
        r#""slTriggerPx":"36000""#,
        &format!(r#""slTriggerPx":"{sl}""#),
    )
}

#[test]
fn a_confirming_read_applies_an_independent_leg_change_it_fences() {
    let (mut e, _, business) = live();
    frame(&mut e, business, &oco_at("36000", "42000", 1_000), 5.0);
    let write = amend(&mut e, "91_tp", Some(42500.0), None, 6.0);
    // The stop moved elsewhere meanwhile; the read shows both.
    ack_and_read(
        &mut e,
        &write,
        &algo_ack("91"),
        &oco_at("36500", "42500", 2_000),
        7.0,
    );
    assert_eq!(row(&e, "91_tp").price, 42500.0);
    assert_eq!(row(&e, "91_sl").price, 36500.0);
    // The same state's frame at the fenced time is no conflict.
    e.handle(
        8.0,
        Event::WsMessage {
            socket: business,
            text: &format!(
                r#"{{"arg":{{"channel":"orders-algo"}},"data":[{}]}}"#,
                oco_at("36500", "42500", 2_000)
            ),
        },
    );
    let out = prepared(&mut e, 8.0);
    assert_eq!(row(&e, "91_sl").price, 36500.0);
    assert!(!census_requested(&out), "{out:?}");
}

#[test]
fn an_equal_time_frame_never_lowers_the_fill() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "2", 1_000, ""), 5.0);
    frame(&mut e, private, &order("38000", "4", "1", 1_000, ""), 6.0);
    let kept = row(&e, "123");
    assert!((kept.filled - 0.02).abs() < 1e-12, "{kept:?}");
}

#[test]
fn an_equal_time_census_row_never_lowers_the_fill() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "2", 2_000, ""), 5.0);
    // An edit's read fails, so a census goes out after the frame landed.
    let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
    let out = answer_with(&mut e, &write, 200, &ord_ack(), 6.5);
    let read = read_request(&out).expect("a read-back");
    let out = answer_with(&mut e, &read, 500, "gateway", 7.0);
    let census: Vec<Action> = out
        .into_iter()
        .filter(|a| matches!(a, Action::Http(r) if r.url.contains("orders-pending")))
        .collect();
    assert!(!census.is_empty());
    answer(&mut e, census, &order("38000", "4", "1", 2_000, ""), 8.0);
    let kept = row(&e, "123");
    assert!((kept.filled - 0.02).abs() < 1e-12, "{kept:?}");
}

#[test]
fn a_read_back_older_than_the_stored_row_still_takes_its_fill() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
    let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
    let out = answer_with(&mut e, &write, 200, &ord_ack(), 6.5);
    let read = read_request(&out).expect("a read-back");
    frame(&mut e, private, &order("38500", "4", "0", 3_000, ""), 7.0);
    answer_with(
        &mut e,
        &read,
        200,
        &envelope(&order("38500", "4", "2", 2_000, "")),
        7.5,
    );
    let kept = row(&e, "123");
    assert_eq!(kept.price, 38500.0);
    assert!((kept.filled - 0.02).abs() < 1e-12, "{kept:?}");
}

#[test]
fn a_census_after_an_untimed_frame_restores_the_venue_state() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
    let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
    ack_and_read(
        &mut e,
        &write,
        &ord_ack(),
        &order("38500", "4", "0", 2_000, ""),
        7.0,
    );
    // A delayed untimed frame lands, being unordered.
    frame(
        &mut e,
        private,
        &order("38000", "4", "0", 0, "").replace(r#","uTime":"0""#, ""),
        8.0,
    );
    assert_eq!(row(&e, "123").price, 38000.0);
    // The next edit's read fails, so a census reads the venue's real state.
    let write = amend(&mut e, "123", Some(38600.0), None, 9.0);
    let out = answer_with(&mut e, &write, 200, &ord_ack(), 9.5);
    let read = read_request(&out).expect("a read-back");
    let out = answer_with(&mut e, &read, 500, "gateway", 10.0);
    let census: Vec<Action> = out
        .into_iter()
        .filter(|a| matches!(a, Action::Http(r) if r.url.contains("orders-pending")))
        .collect();
    assert!(!census.is_empty());
    answer(&mut e, census, &order("38500", "4", "0", 2_000, ""), 11.0);
    assert_eq!(row(&e, "123").price, 38500.0);
}

#[test]
fn a_stale_census_rows_fill_survives_a_fresher_frame() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
    let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
    let out = answer_with(&mut e, &write, 200, &ord_ack(), 6.5);
    let read = read_request(&out).expect("a read-back");
    let out = answer_with(&mut e, &read, 500, "gateway", 7.0);
    let census: Vec<Action> = out
        .into_iter()
        .filter(|a| matches!(a, Action::Http(r) if r.url.contains("orders-pending")))
        .collect();
    // A frame lands after the census went out; the census answers from before it.
    frame(&mut e, private, &order("38000", "4", "0", 2_000, ""), 8.0);
    answer(&mut e, census, &order("38000", "4", "2", 1_500, ""), 9.0);
    let kept = row(&e, "123");
    assert!((kept.filled - 0.02).abs() < 1e-12, "{kept:?}");
}

#[test]
fn a_census_settles_an_update_in_the_same_venue_millisecond() {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 2_000, ""), 5.0);
    // A later venue update in the same millisecond cannot be ordered: a census.
    e.handle(
        6.0,
        Event::WsMessage {
            socket: private,
            text: &format!(
                r#"{{"arg":{{"channel":"orders"}},"data":[{}]}}"#,
                order("38100", "4", "0", 2_000, "")
            ),
        },
    );
    let census: Vec<Action> = prepared(&mut e, 6.0)
        .into_iter()
        .filter(|a| matches!(a, Action::Http(r) if r.url.contains("orders-pending")))
        .collect();
    assert!(!census.is_empty());
    assert_eq!(row(&e, "123").price, 38000.0);
    // `answer` follows every read the census leads to, so a re-read loop never ends.
    answer(&mut e, census, &order("38100", "4", "0", 2_000, ""), 7.0);
    assert_eq!(row(&e, "123").price, 38100.0);
}
