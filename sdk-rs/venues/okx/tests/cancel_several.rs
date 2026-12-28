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
    e.handle(
        5.,
        Event::Command(Command::CancelOrders {
            command: OWNER,
            ids: ids.iter().map(|id| (*id).to_owned()).collect(),
        }),
    );
    let mut run = Run {
        sent: Vec::new(),
        end: None,
    };
    let mut out = prepared(e, 5.);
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
                        let client = if id == "1" {
                            format!("{LINK}B")
                        } else {
                            String::new()
                        };
                        let state = envelope(&format!(
                            r#"{{"instId":"BTC-USDT-SWAP","ordId":"{id}","clOrdId":"{client}","state":"canceled","accFillSz":"0","sz":"1","side":"buy","ordType":"limit"}}"#
                        ));
                        reply(e, &action, &state, 6. + f64::from(step));
                    }
                }
                Action::Http(r) => {
                    let mut rows: Vec<serde_json::Value> =
                        serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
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
                    reply(e, &action, &body, 6. + f64::from(step));
                }
                _ => {}
            }
        }
        next.extend(prepared(e, 6. + f64::from(step)));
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
        assert!(
            error.message.contains("may still be open"),
            "{}",
            error.message
        );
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
