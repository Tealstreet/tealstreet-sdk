//! TEAL-226: OKX documents an amend ack's `sCode` `0` as accepted; the final result
//! arrives later in the order frame's `amendResult`. So the ack answers the command and
//! moves no row: the burst it ends gets a census 250 ms after its last ack, and one
//! confirming census 2 s after it, past a replica that lagged the first.
//! https://www.okx.com/docs-v5/en/#order-book-trading-trade-post-amend-order
#![allow(dead_code)]
mod support;
use crate::support::FixtureOptions as Options;
use crate::support::*;
use safe_cex_engine::model::{Order, OrderStatus};
use safe_cex_engine::{
    Action, Command, Engine, Event, Method, Notice, Response, SocketId, TimerId,
};
use safe_cex_venue_okx::Okx;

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
fn row(e: &Engine<Okx>, id: &str) -> Order {
    e.store().order(id).cloned().expect("stored row")
}

fn shape(e: &Engine<Okx>, id: &str) -> (f64, f64, OrderStatus) {
    let o = row(e, id);
    (o.price, o.amount, o.status)
}

/// The timer `out` armed for `at_ms`.
fn timer_at(out: &[Action], at_ms: f64) -> TimerId {
    out.iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms: at } if *at == at_ms => Some(*timer),
            _ => None,
        })
        .unwrap_or_else(|| panic!("a timer at {at_ms}: {out:?}"))
}

fn fire(e: &mut Engine<Okx>, timer: TimerId, now: f64) -> Vec<Action> {
    e.handle(now, Event::TimerFired { timer });
    prepared(e, now)
}

/// The census pages among `out`.
fn census(out: &[Action]) -> Vec<Action> {
    out.iter()
        .filter(|a| {
            matches!(a, Action::Http(r) if r.method == Method::Get
                && (r.url.contains("/orders-pending?") || r.url.contains("/orders-algo-pending?")))
        })
        .cloned()
        .collect()
}

/// The `123` limit resting at 38000 x 4, amended to 38500 and acknowledged at 7 ms.
fn acked() -> (Engine<Okx>, Vec<Action>) {
    let (mut e, private, _) = live();
    frame(&mut e, private, &order("38000", "4", "0", 1_000, ""), 5.0);
    let write = amend(&mut e, "123", Some(38500.0), None, 6.0);
    let out = answer_with(&mut e, &write, 200, &ord_ack(), 7.0);
    (e, out)
}

#[test]
fn an_amend_ack_answers_the_command_but_never_moves_the_row() {
    let (e, out) = acked();
    assert!(done(&out), "{out:?}");
    assert!(census(&out).is_empty(), "no read at the ack: {out:?}");
    assert_eq!(shape(&e, "123"), (38000.0, 4.0, OrderStatus::Open));
}

#[test]
fn the_census_an_amend_asks_for_lands_the_row() {
    let (mut e, out) = acked();
    let out = fire(&mut e, timer_at(&out, 257.0), 257.0);
    let pages = census(&out);
    assert!(!pages.is_empty(), "a census at 250 ms: {out:?}");
    answer(&mut e, pages, &order("38500", "4", "0", 2_000, ""), 260.0);
    assert_eq!(shape(&e, "123"), (38500.0, 4.0, OrderStatus::Open));
}

#[test]
fn the_confirming_census_lands_an_edit_a_lagging_one_still_missed() {
    let (mut e, out) = acked();
    let (first, confirm) = (timer_at(&out, 257.0), timer_at(&out, 2_007.0));
    let pages = census(&fire(&mut e, first, 257.0));
    answer(&mut e, pages, &order("38000", "4", "0", 1_000, ""), 260.0);
    assert_eq!(row(&e, "123").price, 38000.0, "the lagging census");
    let pages = census(&fire(&mut e, confirm, 2_007.0));
    assert!(!pages.is_empty(), "a confirming census at 2 s");
    answer(&mut e, pages, &order("38500", "4", "0", 2_000, ""), 2_010.0);
    assert_eq!(row(&e, "123").price, 38500.0);
}

#[test]
fn an_amend_burst_costs_at_most_two_censuses() {
    let (mut e, out) = acked();
    let stale = [timer_at(&out, 257.0), timer_at(&out, 2_007.0)];
    let write = amend(&mut e, "123", Some(38600.0), None, 100.0);
    let out = answer_with(&mut e, &write, 200, &ord_ack(), 101.0);
    assert!(done(&out), "{out:?}");
    for timer in stale {
        assert!(
            out.iter()
                .any(|a| matches!(a, Action::ClearTimer { timer: t } if *t == timer)),
            "the first ack's census is cleared: {out:?}"
        );
    }
    let mut reads = 0;
    for at in [351.0, 2_101.0] {
        let pages = census(&fire(&mut e, timer_at(&out, at), at));
        reads += usize::from(!pages.is_empty());
        answer(
            &mut e,
            pages,
            &order("38600", "4", "0", 2_000, ""),
            at + 1.0,
        );
    }
    assert_eq!(reads, 2);
    assert_eq!(row(&e, "123").price, 38600.0);
}

#[test]
fn a_census_running_at_the_timer_owes_one_after_it() {
    let (mut e, out) = acked();
    let (first, confirm) = (timer_at(&out, 257.0), timer_at(&out, 2_007.0));
    let running = census(&fire(&mut e, first, 257.0));
    assert!(!running.is_empty());
    assert!(
        census(&fire(&mut e, confirm, 2_007.0)).is_empty(),
        "no second census while one runs"
    );
    // The running census pages one kind at a time; its last page owes the next census.
    let mut next = Vec::new();
    let mut pending = running;
    while let Some(page) = pending.pop() {
        let Action::Http(r) = &page else { continue };
        let body = if r.url.contains("/orders-pending?") {
            envelope(&order("38000", "4", "0", 1_000, ""))
        } else {
            envelope("")
        };
        let out = answer_with(&mut e, &page, 200, &body, 2_010.0);
        let pages = census(&out);
        if pages
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.contains("/orders-pending?")))
        {
            next = pages;
        } else {
            pending.extend(pages);
        }
        pending.extend(out.into_iter().filter(|a| matches!(a, Action::Http(r) if r.method == Method::Get && !r.url.contains("pending"))));
    }
    assert!(!next.is_empty(), "a census follows the running one");
    answer(&mut e, next, &order("38500", "4", "0", 2_000, ""), 2_020.0);
    assert_eq!(row(&e, "123").price, 38500.0);
}

fn algo_ack(id: &str) -> String {
    envelope(&format!(
        r#"{{"algoId":"{id}","algoClOrdId":"","reqId":"","sCode":"0","sMsg":""}}"#
    ))
}

/// Answers a census whose `ordType` page lists `row`; every other page is empty.
fn answer_algos(e: &mut Engine<Okx>, mut requests: Vec<Action>, kind: &str, row: &str, at: f64) {
    while let Some(a) = requests.pop() {
        let Action::Http(r) = &a else { continue };
        let body = if r.url.contains(&format!("ordType={kind}")) {
            envelope(row)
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

#[test]
fn a_trigger_algo_amend_ack_waits_for_its_census() {
    let (mut e, _, business) = live();
    frame(&mut e, business, &trigger("41000", 1_000), 5.0);
    let id = e
        .store()
        .orders()
        .iter()
        .find(|o| o.id.starts_with("88"))
        .map(|o| o.id.clone())
        .expect("trigger row");
    let write = amend(&mut e, &id, Some(41500.0), None, 6.0);
    assert!(matches!(&write, Action::Http(r) if r.url.ends_with("/api/v5/trade/amend-algos")));
    let out = answer_with(&mut e, &write, 200, &algo_ack("88"), 7.0);
    assert!(done(&out), "{out:?}");
    assert_eq!(row(&e, &id).price, 41000.0, "the ack moves nothing");
    let pages = census(&fire(&mut e, timer_at(&out, 257.0), 257.0));
    assert!(!pages.is_empty(), "a census at 250 ms");
    answer_algos(&mut e, pages, "trigger", &trigger("41500", 2_000), 260.0);
    assert_eq!(row(&e, &id).price, 41500.0);
}

#[test]
fn an_oco_leg_amend_ack_waits_for_its_census() {
    let (mut e, _, business) = live();
    frame(&mut e, business, &oco("42000", "2", 1_000), 5.0);
    let write = amend(&mut e, "91_tp", Some(42500.0), Some(3.0), 6.0);
    assert!(matches!(&write, Action::Http(r) if r.url.ends_with("/api/v5/trade/amend-algos")));
    let out = answer_with(&mut e, &write, 200, &algo_ack("91"), 7.0);
    assert!(done(&out), "{out:?}");
    let tp = row(&e, "91_tp");
    assert_eq!(
        (tp.price, tp.amount),
        (42000.0, 2.0),
        "the ack moves nothing"
    );
    let pages = census(&fire(&mut e, timer_at(&out, 257.0), 257.0));
    assert!(!pages.is_empty(), "a census at 250 ms");
    answer_algos(&mut e, pages, "oco", &oco("42500", "3", 2_000), 260.0);
    let (tp, sl) = (row(&e, "91_tp"), row(&e, "91_sl"));
    assert_eq!((tp.price, tp.amount), (42500.0, 3.0));
    assert_eq!(sl.amount, 3.0);
}

#[test]
fn a_census_started_before_an_ack_owes_one_after_it() {
    let (mut e, out) = acked();
    // The first amend's census goes out and stays unanswered.
    let before = census(&fire(&mut e, timer_at(&out, 257.0), 257.0));
    assert!(!before.is_empty());
    // A second amend is acknowledged while it is out, so it may predate this edit.
    let write = amend(&mut e, "123", Some(38600.0), None, 300.0);
    let out = answer_with(&mut e, &write, 200, &ord_ack(), 301.0);
    assert!(
        census(&fire(&mut e, timer_at(&out, 551.0), 551.0)).is_empty(),
        "one census at a time"
    );
    let mut next = Vec::new();
    let mut pending = before;
    while let Some(page) = pending.pop() {
        let Action::Http(r) = &page else { continue };
        let body = if r.url.contains("/orders-pending?") {
            envelope(&order("38500", "4", "0", 2_000, ""))
        } else {
            envelope("")
        };
        let out = answer_with(&mut e, &page, 200, &body, 560.0);
        let pages = census(&out);
        if pages
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.contains("/orders-pending?")))
        {
            next = pages;
        } else {
            pending.extend(pages);
        }
        pending.extend(out.into_iter().filter(|a| matches!(a, Action::Http(r) if r.method == Method::Get && !r.url.contains("pending"))));
    }
    assert!(
        !next.is_empty(),
        "the census that predates the ack is followed by one after it"
    );
    answer(&mut e, next, &order("38600", "4", "0", 3_000, ""), 570.0);
    assert_eq!(row(&e, "123").price, 38600.0);
}
