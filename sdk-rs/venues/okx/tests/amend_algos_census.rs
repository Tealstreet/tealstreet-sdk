//! TEAL-231: a cancel's leg deletion and a placement's leg join both go through
//! `amend-algos`, whose `sCode` `0` OKX documents as accepted, not applied. So the
//! ack answers the command and moves no row; the census it asks for (250 ms, then a
//! confirming one at 2 s, as for edits under TEAL-226) moves the legs.
//! https://www.okx.com/docs-v5/en/#order-book-trading-algo-trading-post-amend-algo-order
#![allow(dead_code)]
mod support;
use crate::support::FixtureOptions as Options;
use crate::support::*;
use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::{
    Action, Command, Engine, Event, Method, Notice, Outcome, Response, SocketId, TimerId,
};
use safe_cex_venue_okx::Okx;

/// The entire-position algo `77` on BTC: `kind` is `oco` or `conditional`, and an
/// empty trigger leaves that leg out.
fn full(kind: &str, sl: &str, tp: &str, updated: u64) -> String {
    format!(
        r#"{{"instType":"SWAP","instId":"BTC-USDT-SWAP","algoId":"77","ordType":"{kind}","state":"live","side":"sell","posSide":"net","sz":"","closeFraction":"1","slTriggerPx":"{sl}","slOrdPx":"-1","slTriggerPxType":"last","tpTriggerPx":"{tp}","tpOrdPx":"-1","tpTriggerPxType":"last","reduceOnly":"true","uTime":"{updated}"}}"#
    )
}

const FULL_TP: &str =
    r#"{"symbol":"BTCUSDT","type":"take_profit_market","side":"sell","amount":0,"price":42000}"#;

const ALGO_ACK: &str = r#"{"code":"0","msg":"","data":[{"algoId":"77","algoClOrdId":"","reqId":"","sCode":"0","sMsg":""}]}"#;

/// A ready account with both private sockets logged in and an empty census.
fn live() -> (Engine<Okx>, SocketId) {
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
        for action in prepared(&mut e, 4.0) {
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
    answer(&mut e, pending, None, 5.0);
    (e, business)
}

/// Answers the reads in `requests`, and any they lead to. `algo` is the one
/// algo row the census lists, on its own `ordType` page.
fn answer(e: &mut Engine<Okx>, mut requests: Vec<Action>, algo: Option<&str>, at: f64) {
    while let Some(a) = requests.pop() {
        let Action::Http(r) = &a else { continue };
        let listed = algo.filter(|row| {
            let kind = serde_json::from_str::<serde_json::Value>(row).unwrap()["ordType"]
                .as_str()
                .map(str::to_owned)
                .unwrap();
            r.url.contains(&format!("ordType={kind}"))
        });
        let body = if r.url.contains("account-position-risk") {
            envelope(r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#)
        } else {
            envelope(listed.unwrap_or(""))
        };
        reply(e, &a, &body, at);
        requests.extend(
            prepared(e, at)
                .into_iter()
                .filter(|a| matches!(a, Action::Http(_))),
        );
    }
}

fn frame(e: &mut Engine<Okx>, business: SocketId, row: &str, now: f64) {
    e.handle(
        now,
        Event::WsMessage {
            socket: business,
            text: &format!(r#"{{"arg":{{"channel":"orders-algo"}},"data":[{row}]}}"#),
        },
    );
    let _ = prepared(e, now);
}

fn writes(out: &[Action]) -> Vec<&Action> {
    out.iter()
        .filter(|a| matches!(a, Action::Http(r) if r.method != Method::Get))
        .collect()
}

fn the_write(out: &[Action]) -> Action {
    let sent = writes(out);
    assert_eq!(sent.len(), 1, "{out:?}");
    assert!(
        matches!(sent[0], Action::Http(r) if r.url.ends_with("/api/v5/trade/amend-algos")),
        "{out:?}"
    );
    sent[0].clone()
}

fn respond(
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

fn done(out: &[Action]) -> Option<&str> {
    out.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandDone { command: 1, result }) => Some(result.as_str()),
        _ => None,
    })
}

fn failed(out: &[Action]) -> Option<&safe_cex_engine::VenueError> {
    out.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { command: 1, error }) => Some(error),
        _ => None,
    })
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

fn armed(out: &[Action], at_ms: f64) -> bool {
    out.iter()
        .any(|a| matches!(a, Action::SetTimer { at_ms: at, .. } if *at == at_ms))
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

fn ids(e: &Engine<Okx>) -> Vec<String> {
    let mut ids: Vec<String> = e
        .store()
        .orders()
        .iter()
        .filter(|o| o.id.starts_with("77"))
        .map(|o| o.id.clone())
        .collect();
    ids.sort();
    ids
}

/// A full stop-only algo, joined by a full TP whose ack lands at 7 ms.
fn joined() -> (Engine<Okx>, Vec<Action>) {
    let (mut e, business) = live();
    frame(
        &mut e,
        business,
        &full("conditional", "36000", "", 1_000),
        5.0,
    );
    assert_eq!(ids(&e), ["77_sl"]);
    e.handle(
        6.0,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![serde_json::from_str(FULL_TP).unwrap()],
        }),
    );
    let write = the_write(&prepared(&mut e, 6.0));
    let out = respond(&mut e, &write, 200, ALGO_ACK, 7.0);
    (e, out)
}

/// A full two-leg algo whose TP leg is deleted, acknowledged at 7 ms.
fn deleted() -> (Engine<Okx>, Vec<Action>) {
    let (mut e, business) = live();
    frame(&mut e, business, &full("oco", "36000", "42000", 1_000), 5.0);
    assert_eq!(ids(&e), ["77_sl", "77_tp"]);
    e.handle(
        6.0,
        Event::Command(Command::CancelOrders {
            command: 1,
            ids: vec!["77_tp".into()],
        }),
    );
    let write = the_write(&prepared(&mut e, 6.0));
    let Action::Http(r) = &write else {
        unreachable!()
    };
    let body: serde_json::Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["newTpTriggerPx"], "0", "{body}");
    let out = respond(&mut e, &write, 200, ALGO_ACK, 7.0);
    (e, out)
}

#[test]
fn a_join_ack_answers_the_placement_but_never_adds_the_leg() {
    let (e, out) = joined();
    assert_eq!(done(&out), Some("[\"77\"]"), "{out:?}");
    assert!(census(&out).is_empty(), "no read at the ack: {out:?}");
    assert_eq!(ids(&e), ["77_sl"], "the ack adds no leg");
}

#[test]
fn the_census_a_join_asks_for_lands_the_joined_leg() {
    let (mut e, out) = joined();
    let pages = census(&fire(&mut e, timer_at(&out, 257.0), 257.0));
    assert!(!pages.is_empty(), "a census at 250 ms: {out:?}");
    answer(
        &mut e,
        pages,
        Some(&full("oco", "36000", "42000", 2_000)),
        260.0,
    );
    assert_eq!(ids(&e), ["77_sl", "77_tp"]);
    assert_eq!(e.store().order("77_tp").unwrap().price, 42000.0);
}

#[test]
fn the_confirming_census_lands_a_join_a_lagging_one_still_missed() {
    let (mut e, out) = joined();
    let (first, confirm) = (timer_at(&out, 257.0), timer_at(&out, 2_007.0));
    let pages = census(&fire(&mut e, first, 257.0));
    answer(
        &mut e,
        pages,
        Some(&full("conditional", "36000", "", 1_000)),
        260.0,
    );
    assert_eq!(ids(&e), ["77_sl"], "the lagging census");
    let pages = census(&fire(&mut e, confirm, 2_007.0));
    assert!(!pages.is_empty(), "a confirming census at 2 s");
    answer(
        &mut e,
        pages,
        Some(&full("oco", "36000", "42000", 2_000)),
        2_010.0,
    );
    assert_eq!(ids(&e), ["77_sl", "77_tp"]);
}

/// A join OKX accepted but then failed: the census still shows the stop alone,
/// and nothing claims the TP was added.
#[test]
fn a_join_that_failed_after_its_ack_never_shows_the_leg() {
    let (mut e, out) = joined();
    for at in [257.0, 2_007.0] {
        let pages = census(&fire(&mut e, timer_at(&out, at), at));
        answer(
            &mut e,
            pages,
            Some(&full("conditional", "36000", "", 1_000)),
            at + 1.0,
        );
        assert_eq!(ids(&e), ["77_sl"]);
    }
}

#[test]
fn a_leg_deletion_ack_answers_the_cancel_but_never_removes_the_leg() {
    let (e, out) = deleted();
    assert_eq!(done(&out), Some("[]"), "{out:?}");
    assert!(census(&out).is_empty(), "no read at the ack: {out:?}");
    assert_eq!(ids(&e), ["77_sl", "77_tp"], "the ack removes no leg");
    for id in ["77_sl", "77_tp"] {
        assert_eq!(
            e.store().order(id).unwrap().status,
            OrderStatus::Open,
            "{id}"
        );
    }
}

#[test]
fn the_census_a_leg_deletion_asks_for_removes_the_leg() {
    let (mut e, out) = deleted();
    let pages = census(&fire(&mut e, timer_at(&out, 257.0), 257.0));
    assert!(!pages.is_empty(), "a census at 250 ms: {out:?}");
    answer(
        &mut e,
        pages,
        Some(&full("conditional", "36000", "", 2_000)),
        260.0,
    );
    assert_eq!(ids(&e), ["77_sl"]);
}

#[test]
fn the_confirming_census_removes_a_leg_a_lagging_one_still_listed() {
    let (mut e, out) = deleted();
    let (first, confirm) = (timer_at(&out, 257.0), timer_at(&out, 2_007.0));
    let pages = census(&fire(&mut e, first, 257.0));
    answer(
        &mut e,
        pages,
        Some(&full("oco", "36000", "42000", 1_000)),
        260.0,
    );
    assert_eq!(ids(&e), ["77_sl", "77_tp"], "the lagging census");
    let pages = census(&fire(&mut e, confirm, 2_007.0));
    assert!(!pages.is_empty(), "a confirming census at 2 s");
    answer(
        &mut e,
        pages,
        Some(&full("conditional", "36000", "", 2_000)),
        2_010.0,
    );
    assert_eq!(ids(&e), ["77_sl"]);
}

/// A definite refusal moved nothing at OKX: no census is owed.
#[test]
fn a_refused_join_asks_for_no_census() {
    let (mut e, business) = live();
    frame(
        &mut e,
        business,
        &full("conditional", "36000", "", 1_000),
        5.0,
    );
    e.handle(
        6.0,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![serde_json::from_str(FULL_TP).unwrap()],
        }),
    );
    let write = the_write(&prepared(&mut e, 6.0));
    let out = respond(
        &mut e,
        &write,
        200,
        r#"{"code":"1","msg":"","data":[{"algoId":"77","sCode":"51279","sMsg":"TP trigger price cannot be lower than the last price."}]}"#,
        7.0,
    );
    assert_eq!(
        failed(&out).and_then(|e| e.outcome),
        Some(Outcome::Rejected)
    );
    assert!(!armed(&out, 257.0) && !armed(&out, 2_007.0), "{out:?}");
    assert_eq!(ids(&e), ["77_sl"]);
}

/// An unclear answer is Unknown: the write is never sent again, and the census
/// that follows only reads.
#[test]
fn an_unclear_join_or_leg_deletion_is_unknown_and_never_resent() {
    let place = || Command::PlaceOrders {
        command: 1,
        orders: vec![serde_json::from_str(FULL_TP).unwrap()],
    };
    let cancel = || Command::CancelOrders {
        command: 1,
        ids: vec!["77_tp".into()],
    };
    let unavailable = r#"{"code":"50001","msg":"Service temporarily unavailable"}"#;
    let unreadable = r#"{"code":"0","msg":"","data":"#;
    let cases = [
        ("conditional", place(), 500, unavailable),
        ("conditional", place(), 200, unreadable),
        ("oco", cancel(), 500, unavailable),
        ("oco", cancel(), 200, unreadable),
    ];
    for (kind, command, status, body) in cases {
        let (mut e, business) = live();
        let tp = if kind == "oco" { "42000" } else { "" };
        frame(&mut e, business, &full(kind, "36000", tp, 1_000), 5.0);
        let before = ids(&e);
        e.handle(6.0, Event::Command(command));
        let write = the_write(&prepared(&mut e, 6.0));
        let mut out = respond(&mut e, &write, status, body, 7.0);
        let error = failed(&out).unwrap_or_else(|| panic!("{kind} {status}: {out:?}"));
        assert_eq!(
            error.outcome,
            Some(Outcome::Unknown),
            "{kind} {status}: {error:?}"
        );
        assert_eq!(
            ids(&e),
            before,
            "{kind} {status}: an unclear answer moves nothing"
        );
        // Run every timer and read the engine arms for the next 5 s: none writes.
        let mut now = 7.0;
        for _ in 0..20 {
            assert!(
                writes(&out).is_empty(),
                "{kind} {status}: never resent: {out:?}"
            );
            let reads: Vec<Action> = out
                .iter()
                .filter(|a| matches!(a, Action::Http(r) if r.method == Method::Get))
                .cloned()
                .collect();
            let timers: Vec<(TimerId, f64)> = out
                .iter()
                .filter_map(|a| match a {
                    Action::SetTimer { timer, at_ms } if *at_ms <= 5_000.0 => {
                        Some((*timer, *at_ms))
                    }
                    _ => None,
                })
                .collect();
            if reads.is_empty() && timers.is_empty() {
                break;
            }
            out = Vec::new();
            for read in reads {
                let Action::Http(r) = &read else { continue };
                let body = if r.url.contains("account-position-risk") {
                    envelope(r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#)
                } else {
                    envelope("")
                };
                reply(&mut e, &read, &body, now);
                out.extend(prepared(&mut e, now));
            }
            for (timer, at) in timers {
                now = now.max(at);
                out.extend(fire(&mut e, timer, now));
            }
        }
        assert!(
            writes(&out).is_empty(),
            "{kind} {status}: never resent: {out:?}"
        );
    }
}

/// TEALSTREET-NEXT-F9N: an edit of a stop whose algo already triggered or was
/// cancelled. OKX answers 51291 ("The bot doesn't exist or has already stopped"):
/// an expected refusal that changed nothing, and the census it asks for takes the
/// dead stop out of the book, since its own frame never came.
#[test]
fn an_edit_of_a_stop_whose_algo_is_gone_is_an_expected_refusal_that_clears_it() {
    let (mut e, business) = live();
    frame(
        &mut e,
        business,
        &full("conditional", "36000", "", 1_000),
        5.0,
    );
    assert_eq!(ids(&e), ["77_sl"]);
    e.handle(
        6.0,
        Event::Command(Command::AmendOrder {
            command: 1,
            id: "77_sl".into(),
            price: Some(35_000.0),
            amount: None,
        }),
    );
    let write = the_write(&prepared(&mut e, 6.0));
    let out = respond(
        &mut e,
        &write,
        200,
        r#"{"code":"1","msg":"","data":[{"algoId":"77","algoClOrdId":"","reqId":"","sCode":"51291","sMsg":"The bot doesn't exist or has already stopped"}]}"#,
        7.0,
    );
    let error = failed(&out).expect("a refused edit");
    assert_eq!(error.outcome, Some(Outcome::Rejected), "{error:?}");
    assert_eq!(error.venue_code.as_deref(), Some("51291"));
    assert_eq!(
        error.cause_code,
        Some(safe_cex_engine::error::ErrorCause::OrderGone),
        "{error:?}"
    );
    // The stop is gone, not standing unchanged.
    assert!(
        !error.message.contains("your stop is unchanged"),
        "{error:?}"
    );
    let pages = census(&fire(&mut e, timer_at(&out, 257.0), 257.0));
    assert!(!pages.is_empty(), "a census at 250 ms: {out:?}");
    answer(&mut e, pages, None, 260.0);
    assert!(ids(&e).is_empty(), "{:?}", ids(&e));
}

/// 51291 on a join is a refused placement, not an edit of an ended stop.
#[test]
fn venue_51291_on_a_join_is_not_an_ended_stop_edit() {
    let (mut e, business) = live();
    frame(
        &mut e,
        business,
        &full("conditional", "36000", "", 1_000),
        5.0,
    );
    e.handle(
        6.0,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![serde_json::from_str(FULL_TP).unwrap()],
        }),
    );
    let write = the_write(&prepared(&mut e, 6.0));
    let out = respond(
        &mut e,
        &write,
        200,
        r#"{"code":"1","msg":"","data":[{"algoId":"77","sCode":"51291","sMsg":"The bot doesn't exist or has already stopped"}]}"#,
        7.0,
    );
    let error = failed(&out).expect("a refused join");
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert_eq!(error.cause_code, None, "{error:?}");
}

/// F9N's 51291 as OKX's whole-envelope refusal, with no rows, is the same ended stop.
#[test]
fn an_edit_of_a_gone_algo_refused_by_the_whole_envelope_is_the_same_expected_refusal() {
    let (mut e, business) = live();
    frame(
        &mut e,
        business,
        &full("conditional", "36000", "", 1_000),
        5.0,
    );
    e.handle(
        6.0,
        Event::Command(Command::AmendOrder {
            command: 1,
            id: "77_sl".into(),
            price: Some(35_000.0),
            amount: None,
        }),
    );
    let write = the_write(&prepared(&mut e, 6.0));
    let out = respond(
        &mut e,
        &write,
        200,
        r#"{"code":"51291","msg":"The bot doesn't exist or has already stopped","data":[]}"#,
        7.0,
    );
    let error = failed(&out).expect("a refused edit");
    assert_eq!(error.outcome, Some(Outcome::Rejected), "{error:?}");
    assert_eq!(
        error.cause_code,
        Some(safe_cex_engine::error::ErrorCause::OrderGone),
        "{error:?}"
    );
    assert!(
        !error.message.contains("your stop is unchanged"),
        "{error:?}"
    );
    let pages = census(&fire(&mut e, timer_at(&out, 257.0), 257.0));
    assert!(!pages.is_empty(), "a census at 250 ms: {out:?}");
    answer(&mut e, pages, None, 260.0);
    assert!(ids(&e).is_empty(), "{:?}", ids(&e));
}

enum Due {
    Read(Action),
    Timer(TimerId),
    /// OKX pushes the stop it did cancel, which can overtake the re-read.
    CancelPush,
    Place,
}

/// Milliseconds from the cancel's answer to the replacement stop being sent, trying every
/// 250 ms as break-even does. One old stop was gone (51400), its sibling cancelled.
fn replacement_sent_after(rtt: f64, push: f64) -> Option<f64> {
    const STOP: &str = r#"{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":36500,"triggerPrice":36500,"reduceOnly":true}"#;
    let (mut e, business) = live();
    let row = |id: &str, state: &str, updated| {
        full("conditional", "36000", "", updated)
            .replace(r#""77""#, &format!(r#""{id}""#))
            .replace(r#""live""#, &format!(r#""{state}""#))
    };
    frame(&mut e, business, &row("77", "live", 1000), 5.);
    frame(&mut e, business, &row("78", "live", 1000), 5.);
    let mut due: Vec<(f64, Due)> = Vec::new();
    let schedule = |due: &mut Vec<(f64, Due)>, out: Vec<Action>, now: f64| {
        for action in out {
            match action {
                Action::Http(ref r) if r.method == Method::Get => {
                    due.push((now + rtt, Due::Read(action)))
                }
                Action::SetTimer { timer, at_ms } => due.push((at_ms.max(now), Due::Timer(timer))),
                _ => {}
            }
        }
    };
    e.handle(
        10_000.,
        Event::Command(Command::CancelOrders {
            command: 1,
            ids: vec!["77_sl".into(), "78_sl".into()],
        }),
    );
    let out = prepared(&mut e, 10_000.);
    let cancel = writes(&out)[0].clone();
    schedule(&mut due, out, 10_000.);
    let answered = 10_001.;
    let gone = r#"{"algoId":"77","sCode":"51400","sMsg":"gone"}"#;
    let cancelled = r#"{"algoId":"78","sCode":"0","sMsg":""}"#;
    let body = format!(r#"{{"code":"0","data":[{gone},{cancelled}]}}"#);
    let out = respond(&mut e, &cancel, 200, &body, answered);
    schedule(&mut due, out, answered);
    due.push((answered + push, Due::CancelPush));
    due.push((answered, Due::Place));
    let mut command = 100;
    loop {
        let next = (0..due.len()).min_by(|a, b| due[*a].0.total_cmp(&due[*b].0))?;
        let (at, event) = due.remove(next);
        if at > answered + 20_000. {
            return None;
        }
        let placing = matches!(event, Due::Place);
        match event {
            Due::Read(read) => {
                let Action::Http(request) = &read else {
                    unreachable!()
                };
                let rows = if request.url.contains("account-position-risk") {
                    r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#
                } else {
                    ""
                };
                reply(&mut e, &read, &envelope(rows), at);
            }
            Due::Timer(timer) => e.handle(at, Event::TimerFired { timer }),
            Due::CancelPush => {
                let data = row("78", "canceled", 2000);
                let text = format!(r#"{{"arg":{{"channel":"orders-algo"}},"data":[{data}]}}"#);
                e.handle(
                    at,
                    Event::WsMessage {
                        socket: business,
                        text: &text,
                    },
                );
            }
            Due::Place => {
                command += 1;
                let orders = vec![serde_json::from_str(STOP).unwrap()];
                e.handle(at, Event::Command(Command::PlaceOrders { command, orders }));
                due.push((at + 250., Due::Place));
            }
        }
        let out = prepared(&mut e, at);
        if placing && !writes(&out).is_empty() {
            return Some(at - answered);
        }
        schedule(&mut due, out, at);
    }
}

/// TEAL-929: break-even tries its replacement stop for 6 s (`FENCED_REPLACEMENT_WAIT_MS`).
/// A cancel push during the re-read makes OKX read again at 2 s, so 3 s was too short.
#[test]
fn a_replacement_stop_is_sent_within_break_evens_wait_on_a_slow_connection() {
    for rtt in [50., 150., 300., 400.] {
        for push in [30., 120., 19_000.] {
            let sent = replacement_sent_after(rtt, push);
            assert!(
                sent.is_some_and(|ms| ms > 0. && ms <= 5_000.),
                "rtt {rtt}, push at {push}: {sent:?}"
            );
        }
    }
}
