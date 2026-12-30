//! TEAL-1306: every order of a cancel request gets its own cancel and its own result, in
//! OKX's own batches. A missing or refused one stops no other; a rate limit, a key problem
//! or no answer does, and the rest are not sent.
#![allow(dead_code)]
mod support;

use safe_cex_engine::model::*;
use safe_cex_engine::{Action, Command, Engine, ErrorKind, Event, Method, Notice, VenueError};
use safe_cex_venue_okx::Okx;
use support::*;

const OWNER: u32 = 13;
const LINK: &str = "4415b2ef965e42BCcDeFgHiJkLmLK02";
const OTHER_LINK: &str = "4415b2ef965e42BCcDeFgHiJkLnLK02";
/// Two plain orders and one trigger order: two requests.
const IDS: [&str; 3] = ["101", "102", "201"];
const ACCEPTED: (&str, &str) = ("0", "");
const REFUSED: (&str, &str) = ("51000", "Parameter error");

fn row(id: &str, kind: OrderType, client: &str) -> Order {
    let leg = matches!(kind, OrderType::StopLoss | OrderType::TakeProfit);
    Order {
        id: id.into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind,
        side: if leg { OrderSide::Sell } else { OrderSide::Buy },
        price: 38000.,
        amount: 1.,
        filled: 0.,
        remaining: 1.,
        reduce_only: leg,
        close: None,
        client_order_id: Some(client.into()),
        time_in_force: Some(TimeInForce::GoodTillCancel),
        last_update: 4.,
        trigger_type: Some(StopTriggerType::LastPrice),
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}

fn resting() -> Engine<Okx> {
    let mut e = trading_engine();
    e.store_mut().set_orders(vec![
        row("101", OrderType::Limit, "one"),
        row("102", OrderType::Limit, "two"),
        row("201", OrderType::Conditional, "three"),
    ]);
    e
}

struct Run {
    sent: Vec<Vec<String>>,
    end: Option<Result<String, VenueError>>,
}

/// Cancels `ids`, answering each order as `answer` says and each read as an order that is gone.
fn run(
    e: &mut Engine<Okx>,
    ids: &[&str],
    answer: impl Fn(&str) -> (&'static str, &'static str),
) -> Run {
    run_with(e, ids, answer, |_| None)
}

fn run_with(
    e: &mut Engine<Okx>,
    ids: &[&str],
    answer: impl Fn(&str) -> (&'static str, &'static str),
    whole: impl Fn(usize) -> Option<&'static str>,
) -> Run {
    let cancel = Command::CancelOrders {
        command: OWNER,
        ids: ids.iter().map(|id| (*id).to_owned()).collect(),
    };
    drive(e, cancel, answer, whole)
}

fn drive(
    e: &mut Engine<Okx>,
    cancel: Command,
    answer: impl Fn(&str) -> (&'static str, &'static str),
    whole: impl Fn(usize) -> Option<&'static str>,
) -> Run {
    drive_with(e, cancel, answer, whole, |_| Some(("canceled", "0")))
}

/// `read` gives an entry's state and filled size, or no readable row.
fn drive_with(
    e: &mut Engine<Okx>,
    cancel: Command,
    answer: impl Fn(&str) -> (&'static str, &'static str),
    whole: impl Fn(usize) -> Option<&'static str>,
    read: impl Fn(&str) -> Option<(&'static str, &'static str)>,
) -> Run {
    e.handle(8., Event::Command(cancel));
    let mut run = Run {
        sent: Vec::new(),
        end: None,
    };
    let mut out = prepared(e, 8.);
    for step in 0..40 {
        let mut next = Vec::new();
        for action in out {
            match &action {
                Action::Notice(Notice::CommandDone {
                    command: OWNER,
                    result,
                }) => {
                    assert!(
                        run.end.replace(Ok(result.clone())).is_none(),
                        "one terminal"
                    );
                }
                Action::Notice(Notice::CommandFailed {
                    command: OWNER,
                    error,
                }) => {
                    assert!(
                        run.end.replace(Err(error.clone())).is_none(),
                        "one terminal"
                    );
                }
                Action::Http(r) if r.method == Method::Get => {
                    if let Some(id) = r.url.split("ordId=").nth(1) {
                        let id = id.split('&').next().unwrap();
                        let client = match id {
                            "1" => format!("{LINK}B"),
                            "2" => format!("{OTHER_LINK}B"),
                            _ => String::new(),
                        };
                        let state = read(id).map_or_else(
                            || r#"{"code":"51603","msg":"Order does not exist","data":[]}"#.into(),
                            |(state, filled)| envelope(&format!(
                            r#"{{"instId":"BTC-USDT-SWAP","ordId":"{id}","clOrdId":"{client}","state":"{state}","accFillSz":"{filled}","sz":"1","side":"buy","ordType":"limit"}}"#
                        )));
                        reply(e, &action, &state, 9. + f64::from(step));
                    }
                }
                Action::Http(r) => {
                    let body: serde_json::Value =
                        serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
                    // A leg of a pair goes by an edit that names one algo.
                    let mut rows = match body {
                        serde_json::Value::Array(rows) => rows,
                        one => vec![one],
                    };
                    let name = |row: &serde_json::Value| {
                        let id = row["ordId"].as_str().or(row["algoId"].as_str());
                        id.unwrap().to_owned()
                    };
                    run.sent.push(rows.iter().map(name).collect());
                    let mut refused = 0;
                    for row in &mut rows {
                        let (code, text) = answer(&name(row));
                        refused += usize::from(code != "0");
                        row["sCode"] = code.into();
                        row["sMsg"] = text.into();
                    }
                    let code = match refused {
                        0 => "0",
                        n if n == rows.len() => "1",
                        _ => "2",
                    };
                    let body = whole(run.sent.len() - 1).map_or_else(
                        || serde_json::json!({"code":code,"msg":"","data":rows}).to_string(),
                        str::to_owned,
                    );
                    reply(e, &action, &body, 9. + f64::from(step));
                }
                _ => {}
            }
        }
        next.extend(prepared(e, 9. + f64::from(step)));
        out = next;
    }
    run
}

fn failure(run: &Run) -> &VenueError {
    run.end
        .as_ref()
        .expect("a terminal")
        .as_ref()
        .expect_err("a failure")
}

fn statuses(error: &VenueError) -> Vec<String> {
    let rows = serde_json::to_value(error.elements.as_ref().unwrap()).unwrap();
    let rows = rows.as_array().unwrap().iter().enumerate();
    rows.map(|(index, row)| {
        assert_eq!(row["index"], index, "the caller's order");
        row["status"].as_str().unwrap().to_owned()
    })
    .collect()
}

#[test]
fn a_missing_order_in_any_place_blocks_no_other() {
    for at in 0..=3 {
        let mut e = resting();
        let mut ids = IDS.to_vec();
        ids.insert(at, "404");
        let run = run(&mut e, &ids, |_| ACCEPTED);
        assert_eq!(run.sent, [vec!["101", "102"], vec!["201"]]);
        let error = failure(&run);
        assert_eq!(error.outcome, None);
        let mut expected = ["applied"; 4];
        expected[at] = "notSent";
        assert_eq!(statuses(error), expected);
    }
}

#[test]
fn a_refused_cancel_in_any_place_stops_no_other() {
    for at in 0..3 {
        let mut e = resting();
        let run = run(
            &mut e,
            &IDS,
            |id| if id == IDS[at] { REFUSED } else { ACCEPTED },
        );
        assert_eq!(run.sent.concat(), IDS);
        let error = failure(&run);
        assert_eq!(error.outcome, None);
        let mut expected = ["applied"; 3];
        expected[at] = "notSent";
        assert_eq!(statuses(error), expected);
        let left = format!("OKX left 1 of 3 orders open: {}", IDS[at]);
        assert!(error.message.contains(&left), "{}", error.message);
    }
}

#[test]
fn a_rate_limit_or_a_key_problem_stops_the_rest_unsent() {
    for (body, kind) in [
        (
            r#"{"code":"50011","msg":"Too Many Requests","data":[]}"#,
            ErrorKind::RateLimited,
        ),
        (
            r#"{"code":"50111","msg":"Invalid OK-ACCESS-KEY","data":[]}"#,
            ErrorKind::AuthInvalid,
        ),
    ] {
        let mut e = resting();
        let run = run_with(&mut e, &IDS, |_| ACCEPTED, |_| Some(body));
        assert_eq!(run.sent, [["101", "102"]], "{kind:?}");
        let error = failure(&run);
        assert_eq!(error.kind, Some(kind));
        assert_eq!(statuses(error)[2], "notSent");
        assert!(!statuses(error).contains(&"applied".to_owned()));
    }
}

/// OKX's own caps are 20 plain orders and 10 trigger orders in one request.
#[test]
fn more_orders_than_a_batch_holds_go_out_in_whole_batches() {
    let mut e = trading_engine();
    let ids: Vec<String> = (0..35).map(|at| format!("{}", 1000 + at)).collect();
    e.store_mut().set_orders(
        ids.iter()
            .enumerate()
            .map(|(at, id)| {
                let kind = if at < 23 {
                    OrderType::Limit
                } else {
                    OrderType::Conditional
                };
                row(id, kind, &format!("own{at}"))
            })
            .collect(),
    );
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let run = run(
        &mut e,
        &ids,
        |id| if id == "1002" { REFUSED } else { ACCEPTED },
    );
    assert_eq!(
        run.sent.iter().map(Vec::len).collect::<Vec<_>>(),
        [20, 3, 10, 2]
    );
    let mut expected = vec!["applied"; 35];
    expected[2] = "notSent";
    assert_eq!(statuses(failure(&run)), expected);
}

/// A list read that dropped a resting order is no proof that it ended.
#[test]
fn an_order_an_out_of_date_list_dropped_still_gets_its_cancel() {
    let mut e = resting();
    let kept = e.store().orders()[..1].to_vec();
    e.store_mut().set_orders(kept);
    let run = run(&mut e, &IDS, |_| ACCEPTED);
    assert_eq!(run.sent.concat(), IDS);
    assert!(matches!(run.end, Some(Ok(_))));
}

/// Every entry is cancelled before the first leg, and what fails on one keeps no other from it.
#[test]
fn a_linked_entry_and_its_named_legs_keep_their_own_results() {
    let book = [
        ("2_sl", OrderType::StopLoss, format!("{LINK}s")),
        ("9", OrderType::Limit, "plain".into()),
        ("3_tp", OrderType::TakeProfit, format!("{LINK}t")),
        ("1", OrderType::Limit, format!("{LINK}B")),
    ];
    for (refused, expected) in [
        (None, ["applied"; 4]),
        (Some("2"), ["notSent", "applied", "applied", "applied"]),
        (Some("9"), ["applied", "notSent", "applied", "applied"]),
        // A live entry keeps the stop and take-profit named with it.
        (Some("1"), ["notSent", "applied", "notSent", "notSent"]),
    ] {
        let mut e = trading_engine();
        e.store_mut().set_orders(
            book.iter()
                .map(|(id, kind, client)| row(id, *kind, client))
                .collect(),
        );
        let ids: Vec<&str> = book.iter().map(|(id, ..)| *id).collect();
        let run = run(&mut e, &ids, |id| {
            if Some(id) == refused {
                REFUSED
            } else {
                ACCEPTED
            }
        });
        assert_eq!(run.sent[0], ["1", "9"], "entries first: {:?}", run.sent);
        if refused == Some("1") {
            assert_eq!(run.sent.len(), 1, "{:?}", run.sent);
        }
        if refused.is_none() {
            assert!(matches!(run.end, Some(Ok(_))));
        } else {
            assert_eq!(
                statuses(failure(&run)),
                expected,
                "{refused:?} {:?}",
                run.sent
            );
        }
    }
}

/// OKX takes 20 plain orders at once, so entry 2 goes in the second request. A refusal in the
/// first one once made the second forget which stop is whose.
#[test]
fn a_refused_entry_in_any_batch_keeps_its_own_stop() {
    let plain: Vec<String> = (100..121).map(|id| id.to_string()).collect();
    let mut book = vec![row("1", OrderType::Limit, &format!("{LINK}B"))];
    book.extend(plain.iter().map(|id| row(id, OrderType::Limit, "plain")));
    book.push(row("2", OrderType::Limit, &format!("{OTHER_LINK}B")));
    for (id, kind, link, mark) in [
        ("11_sl", OrderType::StopLoss, LINK, 's'),
        ("12_tp", OrderType::TakeProfit, LINK, 't'),
        ("21_sl", OrderType::StopLoss, OTHER_LINK, 's'),
        ("22_tp", OrderType::TakeProfit, OTHER_LINK, 't'),
    ] {
        book.push(row(id, kind, &format!("{link}{mark}")));
    }
    let ids: Vec<&str> = book.iter().map(|order| order.id.as_str()).collect();
    for (refused, legs) in [
        (vec!["1"], vec!["21", "22"]),
        (vec!["2"], vec!["11", "12"]),
        (vec!["100", "2"], vec!["11", "12"]),
        (vec!["1", "2"], vec![]),
    ] {
        let mut e = trading_engine();
        e.store_mut().set_orders(book.clone());
        let run = run(&mut e, &ids, |id| {
            if refused.contains(&id) {
                REFUSED
            } else {
                ACCEPTED
            }
        });
        assert_eq!([run.sent[0].len(), run.sent[1].len()], [20, 3]);
        assert_eq!(run.sent[2..].concat(), legs, "{refused:?} refused");
        let expected: Vec<&str> = (ids.iter())
            .map(|id| {
                let kept = refused.iter().any(|entry| {
                    entry == id || entry.len() == 1 && id.starts_with(entry) && id.contains('_')
                });
                if kept { "notSent" } else { "applied" }
            })
            .collect();
        assert_eq!(statuses(failure(&run)), expected, "{refused:?} refused");
    }
}

/// OKX's recorded answer to a cancel of an order that is no longer open, however it ended.
const GONE: (&str, &str) = (
    "51400",
    "Order cancellation failed as the order has been filled, canceled or does not exist.",
);

/// TEAL-1361: an entry that filled just before its cancel leaves a position, and its stop with
/// it. Only a read that shows the entry cancelled with nothing filled lets the stop go.
#[test]
fn an_entry_already_gone_keeps_its_stop_unless_it_ended_unfilled() {
    let book = [
        row("1", OrderType::Limit, &format!("{LINK}B")),
        row("2", OrderType::Limit, &format!("{OTHER_LINK}B")),
        row("11_sl", OrderType::StopLoss, &format!("{LINK}s")),
        row("12_tp", OrderType::TakeProfit, &format!("{LINK}t")),
        row("21_sl", OrderType::StopLoss, &format!("{OTHER_LINK}s")),
        row("22_tp", OrderType::TakeProfit, &format!("{OTHER_LINK}t")),
    ];
    let ids: Vec<&str> = book.iter().map(|order| order.id.as_str()).collect();
    for (read, kept) in [
        (Some(("canceled", "0")), false),
        (Some(("mmp_canceled", "0")), false),
        (Some(("filled", "1")), true),
        (Some(("canceled", "0.4")), true),
        (Some(("canceled", "")), true),
        (Some(("live", "0")), true),
        (Some(("partially_filled", "0.4")), true),
        (None, true),
    ] {
        let mut e = trading_engine();
        e.store_mut().set_orders(book.to_vec());
        let cancel = Command::CancelOrders {
            command: OWNER,
            ids: ids.iter().map(|id| (*id).to_owned()).collect(),
        };
        let answer = |id: &str| if id == "1" { GONE } else { ACCEPTED };
        let own = |id: &str| {
            if id == "1" {
                read
            } else {
                Some(("canceled", "0"))
            }
        };
        let run = drive_with(&mut e, cancel, answer, |_| None, own);
        let legs: &[&str] = if kept {
            &["21", "22"]
        } else {
            &["11", "12", "21", "22"]
        };
        assert_eq!(run.sent[0], ["1", "2"], "{read:?}");
        assert_eq!(run.sent[1..].concat(), legs, "{read:?}");
        if kept {
            let error = failure(&run);
            let rows = statuses(error);
            assert_eq!(
                rows[1..],
                ["applied", "notSent", "notSent", "applied", "applied"],
                "{read:?}"
            );
            let (own, words) = match read {
                Some(("filled", _)) => ("notSent", "had already filled before the cancel"),
                Some(("canceled", _)) => ("applied", ""),
                _ => ("unknown", "whether it filled is not confirmed yet"),
            };
            assert_eq!(rows[0], own, "{read:?}");
            assert!(error.message.contains(words), "{}", error.message);
            assert!(error.message.contains("it was kept"), "{}", error.message);
            for leg in ["11", "12"] {
                let part = format!(
                    "Order {leg} was not cancelled: part of its entry had already filled, so it was kept."
                );
                let told = matches!(read, Some(("canceled", fill)) if fill.parse::<f64>().is_ok_and(|fill| fill > 0.0));
                assert_eq!(error.message.contains(&part), told, "{}", error.message);
            }
        } else {
            assert!(matches!(run.end, Some(Ok(_))), "{read:?} {:?}", run.end);
        }
    }
}

/// How the read of a gone entry can fail without saying anything of it.
#[derive(Clone, Copy, Debug)]
enum Lost {
    Status(u16),
    Unreadable,
    Dropped,
    TimedOut,
}

/// Cancels `ids` with entry 1 gone and its read lost: the algo IDs sent and the command's end.
fn cancel_with_lost_read(ids: &[&str], lost: Lost) -> (Vec<String>, VenueError) {
    let rows = vec![
        row("1", OrderType::Limit, &format!("{LINK}B")),
        row("2", OrderType::Limit, &format!("{OTHER_LINK}B")),
        row("11_sl", OrderType::StopLoss, &format!("{LINK}s")),
        row("12_tp", OrderType::TakeProfit, &format!("{LINK}t")),
        row("21_sl", OrderType::StopLoss, &format!("{OTHER_LINK}s")),
        row("22_tp", OrderType::TakeProfit, &format!("{OTHER_LINK}t")),
        row("31_sl", OrderType::StopLoss, "standalone"),
    ];
    let (mut sent, error) = cancel_rows_with_lost_read(rows, ids, &["1"], lost);
    sent.retain(|id| !["1", "2", "read 1"].contains(&id.as_str()));
    (sent, error)
}

/// The same for any resting orders, with every entry of `gone` closed and its read lost: every
/// order ID sent, and each such read, in order.
fn cancel_rows_with_lost_read(
    rows: Vec<Order>,
    ids: &[&str],
    gone: &[&str],
    lost: Lost,
) -> (Vec<String>, VenueError) {
    let mut e = trading_engine();
    e.store_mut().set_orders(rows);
    let cancel = Command::CancelOrders {
        command: OWNER,
        ids: ids.iter().map(|id| (*id).to_owned()).collect(),
    };
    e.handle(8., Event::Command(cancel));
    let mut out = prepared(&mut e, 8.);
    let (mut sent, mut ends) = (Vec::new(), Vec::new());
    let mut timers = Vec::new();
    for step in 0..4_000 {
        if !ends.is_empty() {
            break;
        }
        // Calls answer within 100 ms; a lost one runs into its own bound.
        let now = 9. + 100. * f64::from(step);
        for action in std::mem::take(&mut out) {
            match &action {
                Action::Http(r)
                    if (r.url.split_once("ordId=")).is_some_and(|(_, id)| gone.contains(&id)) =>
                {
                    sent.push(format!("read {}", r.url.split_once("ordId=").unwrap().1));
                    let (status, body) = match lost {
                        Lost::Status(status) => (status, ""),
                        Lost::Unreadable => (200, "<html>"),
                        Lost::Dropped => {
                            let error = "socket closed";
                            e.handle(
                                now,
                                Event::HttpFailed {
                                    request: r.id,
                                    error,
                                },
                            );
                            continue;
                        }
                        // Nothing comes: the call's own bound ends it.
                        Lost::TimedOut => continue,
                    };
                    let response = safe_cex_engine::Response {
                        status,
                        headers: "",
                        body,
                    };
                    e.handle(
                        now,
                        Event::HttpResponse {
                            request: r.id,
                            response,
                        },
                    );
                }
                Action::Http(r) if r.method == Method::Get => {
                    let row = format!(
                        r#"{{"instId":"BTC-USDT-SWAP","ordId":"2","clOrdId":"{OTHER_LINK}B","state":"canceled","accFillSz":"0","sz":"1","side":"buy","ordType":"limit"}}"#
                    );
                    reply(&mut e, &action, &envelope(&row), now);
                }
                Action::Http(r) => {
                    let mut rows: Vec<serde_json::Value> =
                        serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
                    for row in &mut rows {
                        let id = row["algoId"].as_str().or(row["ordId"].as_str());
                        let gone = (row["ordId"].as_str()).is_some_and(|id| gone.contains(&id));
                        let (code, text) = if gone { GONE } else { ACCEPTED };
                        sent.extend(id.map(str::to_owned));
                        row["sCode"] = code.into();
                        row["sMsg"] = text.into();
                    }
                    let body = serde_json::json!({"code":"2","msg":"","data":rows});
                    reply(&mut e, &action, &body.to_string(), now);
                }
                Action::SetTimer { timer, at_ms } => timers.push((*timer, *at_ms)),
                Action::Notice(Notice::CommandFailed { command, error }) => {
                    assert_eq!(*command, OWNER);
                    ends.push(error.clone());
                }
                Action::Notice(Notice::CommandDone { .. }) => panic!("not a success"),
                _ => {}
            }
        }
        let (due, later): (Vec<_>, Vec<_>) = timers.into_iter().partition(|(_, at)| *at <= now);
        timers = later;
        for (timer, _) in due {
            e.handle(now, Event::TimerFired { timer });
        }
        out = prepared(&mut e, now);
    }
    assert_eq!(ends.len(), 1, "{lost:?} one terminal");
    (sent, ends.remove(0))
}

/// No answer to that read proves nothing either: that entry's legs stay, and only those. Every
/// cancel behind the read still goes out.
#[test]
fn an_entry_already_gone_keeps_only_its_own_legs_when_its_read_fails() {
    for lost in [
        Lost::Status(503),
        Lost::Unreadable,
        Lost::Dropped,
        Lost::TimedOut,
    ] {
        let (sent, error) = cancel_with_lost_read(&["1", "11_sl"], lost);
        assert!(sent.is_empty(), "{lost:?} {sent:?}");
        assert_eq!(statuses(&error), ["unknown", "notSent"], "{lost:?}");

        let ids = ["1", "2", "11_sl", "12_tp", "21_sl", "22_tp", "31_sl"];
        let (sent, error) = cancel_with_lost_read(&ids, lost);
        assert_eq!(sent, ["21", "22", "31"], "{lost:?}");
        let expected = [
            "unknown", "applied", "notSent", "notSent", "applied", "applied", "applied",
        ];
        assert_eq!(statuses(&error), expected, "{lost:?}");
        assert!(error.message.contains("it was kept"), "{}", error.message);
    }
}

/// How the entry ended is said once, whether the cancel went out whole or in parts.
#[test]
fn a_filled_entry_is_told_once() {
    for ids in [&["1", "11_sl"][..], &["1", "11_sl", "404"]] {
        let mut e = trading_engine();
        e.store_mut().set_orders(vec![
            row("1", OrderType::Limit, &format!("{LINK}B")),
            row("11_sl", OrderType::StopLoss, &format!("{LINK}s")),
        ]);
        let cancel = Command::CancelOrders {
            command: OWNER,
            ids: ids.iter().map(|id| (*id).to_owned()).collect(),
        };
        let run = drive_with(
            &mut e,
            cancel,
            |_| GONE,
            |_| None,
            |_| Some(("filled", "1")),
        );
        let message = &failure(&run).message;
        assert_eq!(
            message.matches("had already filled").count(),
            1,
            "{message}"
        );
    }
}

/// TEAL-1361: entry 1 is in no list and OKX's acceptance never came, so nothing tells whether it
/// filled. Its stop stays, while the other orders get their cancels.
#[test]
fn an_unlisted_entry_without_an_acceptance_keeps_the_stop_it_may_own() {
    let mut e = trading_engine();
    e.store_mut().set_orders(vec![
        row("11_sl", OrderType::StopLoss, &format!("{LINK}s")),
        row("2", OrderType::Limit, &format!("{OTHER_LINK}B")),
        row("21_sl", OrderType::StopLoss, &format!("{OTHER_LINK}s")),
        row("22_tp", OrderType::TakeProfit, &format!("{OTHER_LINK}t")),
    ]);
    let run = run(&mut e, &["11_sl", "1", "2", "21_sl", "22_tp"], |_| ACCEPTED);
    assert_eq!(run.sent, [vec!["2"], vec!["21", "22"]]);
    let error = failure(&run);
    assert_eq!(
        statuses(error),
        ["notSent", "notSent", "applied", "applied", "applied"]
    );
    assert!(error.message.contains("it was kept"), "{}", error.message);
}

/// Entry 1 and its stop 2 as OKX accepted them; the entry's row has not arrived.
fn just_placed() -> (Engine<Okx>, String) {
    let mut e = trading_engine();
    let order = r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":38000,"stopLoss":36000}"#;
    e.handle(
        5.,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: vec![serde_json::from_str(order).unwrap()],
        }),
    );
    let mut stop = String::new();
    for (at, answer) in [
        (5., r#"{"ordId":"1","sCode":"0","sMsg":""}"#),
        (6., r#"{"algoId":"2","sCode":"0","sMsg":""}"#),
    ] {
        let out = prepared(&mut e, at);
        let sent = out.iter().find(|a| matches!(a, Action::Http(_))).unwrap();
        let Action::Http(request) = sent else {
            unreachable!()
        };
        let body: serde_json::Value =
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        stop = body["algoClOrdId"].as_str().unwrap_or_default().to_owned();
        reply(&mut e, sent, &envelope(answer), at + 0.5);
    }
    prepared(&mut e, 7.);
    assert!(e.store().orders().is_empty());
    (e, stop)
}

/// The stop's row can arrive first. Its entry is still cancelled before it, and a refused
/// entry keeps it.
#[test]
fn a_just_placed_entry_is_cancelled_before_its_own_stop() {
    for ids in [["2_sl", "1"], ["1", "2_sl"]] {
        for (answer, sent) in [(ACCEPTED, vec!["1", "2"]), (REFUSED, vec!["1"])] {
            let (mut e, client) = just_placed();
            let stop = row("2_sl", OrderType::StopLoss, &client);
            e.store_mut().set_orders(vec![stop]);
            let run = run(&mut e, &ids, |id| if id == "1" { answer } else { ACCEPTED });
            assert_eq!(run.sent.concat(), sent, "{ids:?}");
            if answer == REFUSED {
                let error = failure(&run);
                assert_eq!(statuses(error), ["notSent", "notSent"]);
                assert!(error.message.contains("may still be open"));
                assert!(!error.message.contains("isn’t in your open orders list"));
            }
        }
    }
}

#[test]
fn cancel_all_keeps_the_stop_of_a_just_placed_entry_it_could_not_cancel() {
    let (mut e, _) = just_placed();
    let cancel = Command::CancelSymbolOrders {
        command: OWNER,
        symbol: "BTCUSDT".into(),
    };
    let run = drive(&mut e, cancel, |_| REFUSED, |_| None);
    assert_eq!(run.sent, [["1"]]);
    assert!(failure(&run).message.contains("was kept"));
}

/// One leg of the pair 301 and both of 302: OKX cancels a whole pair before it deletes one leg.
const PAIRS: [&str; 3] = ["301_sl", "302_sl", "302_tp"];

fn pairs() -> Engine<Okx> {
    let mut e = trading_engine();
    let legs = ["301", "302"].iter().flat_map(|pair| {
        [
            row(&format!("{pair}_sl"), OrderType::StopLoss, ""),
            row(&format!("{pair}_tp"), OrderType::TakeProfit, ""),
        ]
    });
    let plain = row("9", OrderType::Limit, "plain");
    e.store_mut().set_orders(legs.chain([plain]).collect());
    e
}

#[test]
fn a_deleted_leg_and_a_whole_pair_keep_their_own_results() {
    for (refused, expected) in [
        ("301", ["notSent", "applied", "applied"]),
        ("302", ["applied", "notSent", "notSent"]),
    ] {
        let mut e = pairs();
        let run = run(&mut e, &PAIRS, |id| {
            if id == refused { REFUSED } else { ACCEPTED }
        });
        assert_eq!(run.sent, [["302"], ["301"]]);
        assert_eq!(statuses(failure(&run)), expected, "{refused}");
    }
}

#[test]
fn a_rate_limited_leg_is_not_told_as_cancelled() {
    let limited = r#"{"code":"50011","msg":"Too Many Requests","data":[]}"#;
    let mut e = pairs();
    let run = run_with(
        &mut e,
        &PAIRS,
        |_| ACCEPTED,
        |at| (at == 1).then_some(limited),
    );
    assert_eq!(run.sent, [["302"], ["301"]], "nothing is sent again");
    let error = failure(&run);
    assert_eq!(error.kind, Some(ErrorKind::RateLimited));
    let rows = statuses(error);
    assert_ne!(rows[0], "applied");
    assert_eq!(rows[1..], ["applied", "applied"]);
}

#[test]
fn an_order_already_gone_beside_a_refused_one_keeps_its_own_result() {
    let mut e = pairs();
    let run = run(
        &mut e,
        &["301_sl", "302_sl", "302_tp", "9"],
        |id| match id {
            "9" => REFUSED,
            "301" => ("51400", "already gone"),
            _ => ACCEPTED,
        },
    );
    assert_eq!(run.sent, [["9"], ["302"], ["301"]]);
    let rows = statuses(failure(&run));
    assert_eq!(rows, ["unknown", "applied", "applied", "notSent"]);
}

/// An answer that proves nothing: that cancel is unknown and never goes out again.
#[test]
fn an_unclear_cancel_is_never_sent_again() {
    for (at, expected) in [
        (0, ["applied", "unknown", "unknown"]),
        (1, ["unknown", "applied", "applied"]),
    ] {
        let mut e = pairs();
        let run = run_with(
            &mut e,
            &PAIRS,
            |_| ACCEPTED,
            |sent| (sent == at).then_some(r#"{"code":"0","msg":"","data":[]}"#),
        );
        assert_eq!(run.sent, [["302"], ["301"]]);
        let error = failure(&run);
        assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
        assert_eq!(statuses(error), expected);
    }
}

/// Cancels entry 1, already cancelled unfilled, and `count` stops that aren't its own. `lost` gives
/// the cancel of its own stop, then left unnamed, no answer. Returns the stops, those sent, the end.
fn cancel_many(
    count: usize,
    lost: bool,
) -> (Vec<String>, Vec<String>, Vec<Result<String, VenueError>>) {
    let many: Vec<String> = (0..count).map(|at| (10_000 + at).to_string()).collect();
    let mut rows = vec![
        row("1", OrderType::Limit, &format!("{LINK}B")),
        row("11_sl", OrderType::StopLoss, &format!("{LINK}s")),
    ];
    let stop = |id: &String| row(&format!("{id}_sl"), OrderType::StopLoss, "standalone");
    rows.extend(many.iter().map(stop));
    let mut e = trading_engine();
    e.store_mut().set_orders(rows);
    let mut ids = vec!["1".to_owned()];
    // Named too, that stop waits for the entry's read, which then goes before every other stop.
    ids.extend((!lost).then(|| "11_sl".to_owned()));
    ids.extend(many.iter().map(|id| format!("{id}_sl")));
    let cancel = Command::CancelOrders {
        command: OWNER,
        ids,
    };
    e.handle(8., Event::Command(cancel));
    let mut out = prepared(&mut e, 8.);
    let (mut sent, mut ends) = (Vec::new(), Vec::new());
    for step in 0..400 {
        let now = 9. + f64::from(step);
        for action in std::mem::take(&mut out) {
            match &action {
                // It was placed without a take-profit.
                Action::Http(r) if r.url.contains(&format!("{LINK}t")) => {
                    let none = r#"{"code":"51603","msg":"Order does not exist","data":[]}"#;
                    reply(&mut e, &action, none, now);
                }
                Action::Http(r) if r.method == Method::Get => {
                    let row = if r.url.contains("order-algo?") {
                        format!(
                            r#"{{"instId":"BTC-USDT-SWAP","algoId":"11","algoClOrdId":"{LINK}s","ordType":"conditional","state":"live","side":"sell","sz":"1","slTriggerPx":"36000","slOrdPx":"-1","slTriggerPxType":"last","reduceOnly":"true"}}"#
                        )
                    } else {
                        format!(
                            r#"{{"instId":"BTC-USDT-SWAP","ordId":"1","clOrdId":"{LINK}B","state":"canceled","accFillSz":"0","sz":"1","side":"buy","ordType":"limit"}}"#
                        )
                    };
                    reply(&mut e, &action, &envelope(&row), now);
                }
                Action::Http(r) => {
                    let mut rows: Vec<serde_json::Value> =
                        serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
                    if lost && rows.iter().any(|row| row["algoId"] == "11") {
                        let error = "socket closed";
                        let request = r.id;
                        e.handle(now, Event::HttpFailed { request, error });
                        continue;
                    }
                    for row in &mut rows {
                        let gone = row["ordId"] == "1";
                        let (code, text) = if gone { GONE } else { ACCEPTED };
                        sent.extend(row["algoId"].as_str().map(str::to_owned));
                        row["sCode"] = code.into();
                        row["sMsg"] = text.into();
                    }
                    let body = serde_json::json!({"code":"2","msg":"","data":rows});
                    reply(&mut e, &action, &body.to_string(), now);
                }
                Action::Notice(Notice::CommandFailed { error, .. }) => {
                    ends.push(Err(error.clone()))
                }
                Action::Notice(Notice::CommandDone { result, .. }) => ends.push(Ok(result.clone())),
                _ => {}
            }
        }
        out = prepared(&mut e, now);
    }
    (many, sent, ends)
}

/// The bound of an entry's clean-up (120 calls) is not for the orders named beside it: 1,300 stops
/// take 130 calls, and all of them go out.
#[test]
fn a_gone_entry_does_not_cut_a_large_cancel_short() {
    for lost in [false, true] {
        let (many, sent, ends) = cancel_many(1_300, lost);
        assert!(many.iter().all(|id| sent.contains(id)), "{lost}");
        assert_eq!(ends.len(), 1, "one terminal");
        // The entry never had a take-profit here, so one it can't find is still warned about.
        let error = ends[0].as_ref().expect_err("a leg is unconfirmed");
        let rows = statuses(error);
        assert_eq!(rows.len(), many.len() + 1 + usize::from(!lost));
        assert_eq!(rows[0], if lost { "unknown" } else { "applied" });
        assert!(rows[1..].iter().all(|row| row == "applied"), "{lost}");
        let warned = error.message.contains("the stop-loss of cancelled entry 1");
        assert_eq!(warned, lost, "{}", error.message);
    }
}

/// The gone entry's read never answers, behind or before any number of batches: every plain order
/// and every other stop is still cancelled, and only the entry's own stop is kept, by its ID.
#[test]
fn a_lost_read_of_a_gone_entry_stops_no_later_batch() {
    // 2,500 orders take more batches than an entry's clean-up has calls.
    for count in [25, 2_500] {
        for lost in [Lost::Status(503), Lost::Dropped, Lost::TimedOut] {
            let plain: Vec<String> = (0..count).map(|at| (10_000 + at).to_string()).collect();
            let mut rows = vec![
                row("1", OrderType::Limit, &format!("{LINK}B")),
                row("11_sl", OrderType::StopLoss, &format!("{LINK}s")),
                row("2", OrderType::Limit, &format!("{OTHER_LINK}B")),
                row("21_sl", OrderType::StopLoss, &format!("{OTHER_LINK}s")),
                row("22_tp", OrderType::TakeProfit, &format!("{OTHER_LINK}t")),
                row("31_sl", OrderType::StopLoss, "standalone"),
            ];
            rows.extend(plain.iter().map(|id| row(id, OrderType::Limit, "plain")));
            let mut ids = vec!["1", "11_sl", "2", "21_sl", "22_tp", "31_sl"];
            ids.extend(plain.iter().map(String::as_str));
            let (sent, error) = cancel_rows_with_lost_read(rows, &ids, &["1"], lost);
            assert_eq!(sent.len(), count + 7, "{count} {lost:?}");
            assert!(!sent.contains(&"11".to_owned()), "{count} {lost:?}");
            let rows = statuses(&error);
            assert_eq!(rows.len(), ids.len());
            for (id, row) in ids.iter().zip(&rows) {
                let expected = match *id {
                    "1" => "unknown",
                    "11_sl" => "notSent",
                    _ => "applied",
                };
                assert_eq!(row, expected, "{count} {lost:?} {id}");
            }
            assert!(
                error
                    .message
                    .ends_with("its entry wasn’t cancelled, so it was kept."),
                "{count} {lost:?} {}",
                error.message
            );
        }
    }
}

fn plain_rows(ids: &[String]) -> impl Iterator<Item = Order> {
    ids.iter().map(|id| row(id, OrderType::Limit, "plain"))
}

/// No plain cancel waits for a read: each may take 5 s, just when orders are filling.
#[test]
fn every_plain_batch_goes_out_before_a_gone_entry_is_read() {
    let plain: Vec<String> = (0..44).map(|at| (10_000 + at).to_string()).collect();
    let mut rows = vec![
        row("1", OrderType::Limit, &format!("{LINK}B")),
        row("11_sl", OrderType::StopLoss, &format!("{LINK}s")),
        row("31_sl", OrderType::StopLoss, "standalone"),
    ];
    rows.extend(plain_rows(&plain));
    let mut ids = vec!["1", "11_sl", "31_sl"];
    ids.extend(plain.iter().map(String::as_str));
    let (sent, error) = cancel_rows_with_lost_read(rows, &ids, &["1"], Lost::TimedOut);
    let mut expected = vec!["1"];
    expected.extend(plain.iter().map(String::as_str));
    // The second read is the engine's own, for the trader's text.
    expected.extend(["read 1", "31", "read 1"]);
    assert_eq!(sent, expected);
    assert_eq!(statuses(&error).len(), ids.len());
}

/// `count` closed entries, each with its own stop, spread over `plain` other orders. `read` of
/// them are read, and only their own stops are kept.
fn many_gone(count: usize, plain: usize, lost: Lost, read: usize) {
    let plain: Vec<String> = (0..plain).map(|at| (10_000 + at).to_string()).collect();
    let link = |at: usize| format!("{:014x}{}", 0x4415_b2ef_9600_u64 + at as u64, &LINK[14..]);
    let entries: Vec<String> = (0..count).map(|at| (500 + at).to_string()).collect();
    let algos: Vec<String> = (0..count).map(|at| format!("{}_sl", 700 + at)).collect();
    let mut rows = Vec::new();
    for at in 0..count {
        rows.push(row(
            &entries[at],
            OrderType::Limit,
            &format!("{}B", link(at)),
        ));
        rows.push(row(
            &algos[at],
            OrderType::StopLoss,
            &format!("{}s", link(at)),
        ));
    }
    rows.push(row("31_sl", OrderType::StopLoss, "standalone"));
    rows.extend(plain_rows(&plain));
    // The last entry is in the last batch, the others in the first ones.
    let mut ids: Vec<&str> = entries[..count - 1].iter().map(String::as_str).collect();
    ids.extend(plain.iter().map(String::as_str));
    ids.push(&entries[count - 1]);
    ids.extend(algos.iter().map(String::as_str));
    ids.push("31_sl");
    let gone: Vec<&str> = entries.iter().map(String::as_str).collect();
    let (sent, error) = cancel_rows_with_lost_read(rows, &ids, &gone, lost);
    // Reads behind the stops are the engine's own, for the trader's text.
    let stops = sent.iter().position(|id| id == "31").expect("sent");
    let was_read = |id: &&String| sent[..stops].contains(&format!("read {id}"));
    assert_eq!(entries.iter().filter(was_read).count(), read, "{lost:?}");
    let rows = statuses(&error);
    assert_eq!(rows.len(), ids.len());
    for (id, row) in ids.iter().zip(&rows) {
        let expected = match *id {
            id if gone.contains(&id) => "unknown",
            id if algos.iter().any(|algo| algo == id) => "notSent",
            _ => "applied",
        };
        assert_eq!(row, expected, "{id}");
    }
}

/// Each read that comes back in time lets the next take a new bound. Twenty that time out in a
/// row end the reading: the entries left keep their stops, and every other cancel goes out.
#[test]
fn many_lost_reads_stop_no_other_cancel() {
    for lost in [Lost::Status(503), Lost::Unreadable, Lost::Dropped] {
        many_gone(45, 10, lost, 45);
        // More reads than one bound has calls.
        many_gone(150, 10, lost, 150);
    }
    many_gone(45, 10, Lost::TimedOut, 20);
}

/// However many plain batches went before, the closed entries are still read.
#[test]
fn gone_entries_are_read_behind_any_number_of_batches() {
    many_gone(3, 2_900, Lost::TimedOut, 3);
}

/// OKX refuses an order of the last plain batch, so the engine gives no bound for the reads
/// behind it: no closed entry is read, each keeps its stop, and every other cancel goes out.
#[test]
fn a_refused_order_in_the_last_plain_batch_keeps_the_closed_entries_stops() {
    let plain: Vec<String> = (0..25).map(|at| (10_000 + at).to_string()).collect();
    let mut e = trading_engine();
    let mut rows = vec![
        row("1", OrderType::Limit, &format!("{LINK}B")),
        row("2", OrderType::Limit, &format!("{OTHER_LINK}B")),
        row("11_sl", OrderType::StopLoss, &format!("{LINK}s")),
        row("21_sl", OrderType::StopLoss, &format!("{OTHER_LINK}s")),
        row("31_sl", OrderType::StopLoss, "standalone"),
    ];
    rows.extend(plain_rows(&plain));
    e.store_mut().set_orders(rows);
    let mut ids = vec!["1", "2", "11_sl", "21_sl", "31_sl"];
    ids.extend(plain.iter().map(String::as_str));
    let cancel = Command::CancelOrders {
        command: OWNER,
        ids: ids.iter().map(|id| (*id).to_owned()).collect(),
    };
    let reads = std::cell::RefCell::new(Vec::new());
    let stops_sent = std::cell::Cell::new(false);
    let run = drive_with(
        &mut e,
        cancel,
        |id| match id {
            "1" | "2" => GONE,
            "10024" => REFUSED,
            "31" => {
                stops_sent.set(true);
                ACCEPTED
            }
            _ => ACCEPTED,
        },
        |_| None,
        |id| {
            reads.borrow_mut().push((id.to_owned(), stops_sent.get()));
            None
        },
    );
    assert_eq!(run.sent.len(), 3, "{:?}", run.sent);
    assert_eq!(run.sent[2], ["31"]);
    // Only the engine's own reads, behind the stops, for the trader's text.
    assert!(reads.borrow().iter().all(|(_, behind)| *behind));
    let rows = statuses(failure(&run));
    assert_eq!(rows.len(), ids.len());
    for (id, row) in ids.iter().zip(&rows) {
        let expected = match *id {
            "1" | "2" => "unknown",
            "11_sl" | "21_sl" | "10024" => "notSent",
            _ => "applied",
        };
        assert_eq!(row, expected, "{id}");
    }
}
