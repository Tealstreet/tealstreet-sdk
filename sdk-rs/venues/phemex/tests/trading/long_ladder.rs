//! Long scaled orders against Phemex's contract limit: 500 requests a minute per user,
//! reads and writes together, counted in a fixed window (measured live 2026-12-26, TEAL-1219).
use super::*;
use safe_cex_engine::write_plan::ElementResult;
use safe_cex_engine::{ErrorKind, Outcome, TimerId, VenueError};
use std::collections::BTreeMap;

const LIMIT: usize = 500;
const LIMITED: &str = r#"{"code":39995,"msg":"Too many requests.","data":null}"#;
const NO_ORDERS: &str = r#"{"code":10002,"msg":"OM_ORDER_NOT_FOUND","data":null}"#;

fn ladder(legs: usize) -> Vec<PlaceOrderOpts> {
    (0..legs)
        .map(|leg| PlaceOrderOpts {
            price: Some(60_000. + leg as f64),
            ..opts(&format!("leg-{leg}"))
        })
        .collect()
}

#[derive(Default)]
struct Run {
    creates: Vec<f64>,
    refused: usize,
    /// Account reads sent while legs were still out.
    reads: usize,
    ended: Option<(f64, Result<usize, VenueError>)>,
}

/// Phemex, `latency` ms away, counting every contract request in its minute. `spent` were
/// already used in the first one; `headers` is whether the host can read what is left.
fn run(legs: usize, latency: f64, spent: usize, headers: bool) -> Run {
    run_orders(ladder(legs), latency, spent, headers)
}

fn run_orders(orders: Vec<PlaceOrderOpts>, latency: f64, spent: usize, headers: bool) -> Run {
    let mut e = rejection_engine(vec![]);
    e.spaced = Some(Default::default());
    let mut out = Run::default();
    let mut minutes = BTreeMap::from([(0_u64, spent)]);
    let mut timers: Vec<(TimerId, f64)> = Vec::new();
    let mut answers: Vec<(f64, HttpRequest)> = Vec::new();
    let mut now = 1000.;
    let mut actions = at(
        &mut e,
        now,
        Event::Command(Command::PlaceOrders { command: 9, orders }),
    );
    loop {
        for action in &actions {
            match action {
                Action::SetTimer { timer, at_ms } => {
                    timers.push((*timer, *at_ms));
                }
                Action::ClearTimer { timer } => {
                    timers.retain(|(id, _)| id != timer);
                }
                Action::Http(request) => {
                    if request.url.contains("/g-orders/create") {
                        out.creates.push(now);
                    } else if request.url.contains("accountPositions") {
                        out.reads += 1;
                    }
                    answers.push((now + latency, request.clone()));
                }
                Action::Notice(Notice::CommandDone { result, .. }) => {
                    let ids: Vec<String> = serde_json::from_str(result).unwrap();
                    out.ended = Some((now, Ok(ids.len())));
                }
                Action::Notice(Notice::CommandFailed { error, .. }) => {
                    out.ended = Some((now, Err(error.clone())));
                }
                _ => {}
            }
        }
        if out.ended.is_some() {
            return out;
        }
        let answer = (answers.iter().enumerate())
            .min_by(|a, b| a.1.0.total_cmp(&b.1.0))
            .map(|(index, (at, _))| (index, *at));
        let timer = (timers.iter()).min_by(|a, b| a.1.total_cmp(&b.1)).copied();
        actions = match (answer, timer) {
            (Some((index, due)), timer) if timer.is_none_or(|(_, at)| due <= at) => {
                now = due;
                let (_, request) = answers.swap_remove(index);
                let used = minutes.entry((now / 60_000.) as u64).or_default();
                *used += 1;
                let left = LIMIT.saturating_sub(*used);
                let limited = *used > LIMIT;
                out.refused += usize::from(limited);
                let body = if limited {
                    LIMITED.to_owned()
                } else if request.url.contains("/g-orders/create") {
                    ack(&request, &format!("id-{}", out.creates.len())).to_string()
                } else if request.url.contains("accountPositions") {
                    let currency = p(&request, "currency").unwrap();
                    json!({"code":0,"data":{"account":{"currency":currency,"accountBalanceRv":"1000","totalUsedBalanceRv":"0"},"positions":[]}}).to_string()
                } else {
                    NO_ORDERS.to_owned()
                };
                let headers = if headers {
                    format!("x-ratelimit-remaining-contract: {left}\r\n")
                } else {
                    String::new()
                };
                at(
                    &mut e,
                    now,
                    Event::HttpResponse {
                        request: request.id,
                        response: Response {
                            status: if limited { 429 } else { 200 },
                            headers: &headers,
                            body: &body,
                        },
                    },
                )
            }
            (_, Some((timer, due))) => {
                now = now.max(due);
                timers.retain(|(id, _)| *id != timer);
                at(&mut e, now, Event::TimerFired { timer })
            }
            _ => panic!("the placement stalled after {} legs", out.creates.len()),
        };
    }
}

fn tally(error: &VenueError) -> (usize, usize, usize) {
    let rows = error.elements.as_ref().expect("a result for every leg");
    rows.iter().fold((0, 0, 0), |mut sum, row| {
        match row.result {
            ElementResult::Placed { .. } | ElementResult::Applied { .. } => sum.0 += 1,
            ElementResult::Unknown { .. } => sum.1 += 1,
            ElementResult::NotSent { .. } => sum.2 += 1,
        }
        sum
    })
}

#[test]
fn long_ladders_place_every_leg_within_the_minute_limit() {
    for legs in [106, 341, 1000] {
        // The page cannot read Phemex's headers, so the pace alone must hold.
        for latency in [5., 205., 1_200.] {
            let out = run(legs, latency, 0, false);
            let (ended, result) = out.ended.expect("ended");
            assert_eq!(result.expect("placed"), legs, "{legs} legs at {latency} ms");
            assert_eq!(out.creates.len(), legs);
            assert_eq!(out.refused, 0, "{legs} legs at {latency} ms");
            // The 2 s poll's two reads, and nothing per leg.
            let polls = ((ended - 1000.) / 2_000.) as usize + 2;
            assert!(out.reads <= 2 * polls, "{} reads in {ended} ms", out.reads);
        }
    }
}

#[test]
fn a_short_ladder_is_not_slowed_down() {
    let out = run(60, 5., 0, false);
    assert_eq!(out.creates.last().copied(), Some(1000. + 59. * 5.));
}

#[test]
fn a_nearly_spent_minute_slows_the_ladder_instead_of_refusing_a_leg() {
    let out = run(341, 205., 350, true);
    assert_eq!(out.ended.unwrap().1.unwrap(), 341);
    assert_eq!(out.refused, 0);
}

#[test]
fn a_ladder_too_slow_for_its_deadline_reports_every_leg_before_it() {
    // The default wait for 341 legs is 120 s plus 2 s for each past 32.
    let deadline = 1000. + 120_000. + 309. * 2_000.;
    let out = run(341, 3_000., 0, false);
    let (ended, result) = out.ended.unwrap();
    let error = result.expect_err("cannot fit");
    assert!(ended < deadline, "{ended}");
    let (placed, unknown, unsent) = tally(&error);
    assert_eq!((placed, unknown), (out.creates.len(), 0));
    assert_eq!(placed + unsent, 341);
    assert_eq!(error.outcome, None, "some legs are live: {error:?}");
    let words = format!("Placed {placed} of 341 orders. {unsent} weren’t sent");
    assert!(error.message.starts_with(&words), "{}", error.message);
}

#[test]
fn a_leg_whose_turn_is_past_the_deadline_is_not_sent() {
    let mut e = rejection_engine(vec![]);
    let mut a = at(
        &mut e,
        1000.,
        Event::Command(Command::PlaceOrders {
            command: 9,
            orders: ladder(8),
        }),
    );
    // Five legs take until 91 s; the last start that still fits the 121 s deadline is 96 s.
    for (leg, now) in [19_000., 37_000., 55_000., 73_000., 91_000.]
        .into_iter()
        .enumerate()
    {
        let request = writes(&a).remove(0);
        let body = ack(&request, &format!("id-{leg}")).to_string();
        a = reply(&mut e, now, &request, 200, &body);
    }
    let request = writes(&a).remove(0);
    let body = ack(&request, "id-5").to_string();
    // Phemex has 50 requests left, so the next leg's turn is 3 s on, at 97 s.
    let a = at(
        &mut e,
        94_000.,
        Event::HttpResponse {
            request: request.id,
            response: Response {
                status: 200,
                headers: "x-ratelimit-remaining-contract: 50\r\n",
                body: &body,
            },
        },
    );
    assert!(writes(&a).is_empty(), "sent past its deadline");
    let error = failure(&a);
    assert_eq!(tally(error), (6, 0, 2));
    assert_eq!(error.outcome, None);
    let words = "Placed 6 of 8 orders. 2 weren’t sent because time ran out.";
    assert_eq!(error.message, words);
}

/// One order Phemex takes only in `lots` parts.
fn split(lots: usize) -> Vec<PlaceOrderOpts> {
    vec![PlaceOrderOpts {
        amount: lots as f64,
        ..opts("")
    }]
}

#[test]
fn one_order_in_many_lots_stays_inside_the_minute_limit() {
    let out = run_orders(split(520), 5., 0, false);
    assert_eq!(out.ended.unwrap().1.expect("placed"), 520);
    assert_eq!((out.creates.len(), out.refused), (520, 0));
}

#[test]
fn one_order_in_more_lots_than_its_wait_fits_says_how_many_were_sent() {
    let out = run_orders(split(700), 5., 0, false);
    let (ended, result) = out.ended.unwrap();
    let error = result.expect_err("cannot fit");
    assert!(ended < 121_000., "{ended}");
    assert_eq!(out.refused, 0);
    let (placed, unknown, unsent) = tally(&error);
    assert_eq!((placed, unknown), (out.creates.len(), 0));
    assert_eq!(placed + unsent, 700);
    assert!(placed > 500, "{placed}");
    assert_eq!(error.outcome, None, "some lots are live: {error:?}");
    let words =
        format!("Placed {placed} of 700 orders. {unsent} weren’t sent because time ran out.");
    assert_eq!(error.message, words);
}

/// Places `legs` until `answered` are acknowledged; returns the next leg's request.
fn part_way(e: &mut Engine<PhemexPerpetuals>, legs: usize, answered: usize) -> HttpRequest {
    let mut a = at(
        e,
        1000.,
        Event::Command(Command::PlaceOrders {
            command: 9,
            orders: ladder(legs),
        }),
    );
    for leg in 0..answered {
        let request = writes(&a).remove(0);
        let body = ack(&request, &format!("id-{leg}")).to_string();
        a = reply(e, 1001. + leg as f64, &request, 200, &body);
    }
    writes(&a).remove(0)
}

fn place_after(e: &mut Engine<PhemexPerpetuals>, now: f64) -> Vec<Action> {
    at(
        e,
        now,
        Event::Command(Command::PlaceOrders {
            command: 10,
            orders: vec![opts("later")],
        }),
    )
}

#[test]
fn a_rate_limited_leg_is_unknown_alone_and_is_read_back_once_the_pause_ends() {
    let mut e = rejection_engine(vec![]);
    let request = part_way(&mut e, 5, 2);
    let a = at(
        &mut e,
        2000.,
        Event::HttpResponse {
            request: request.id,
            response: Response {
                status: 429,
                headers: "x-ratelimit-retry-after-contract: 1\r\n",
                body: LIMITED,
            },
        },
    );
    let error = failure(&a);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.kind, Some(ErrorKind::RateLimited));
    assert_eq!(tally(error), (2, 1, 2));
    assert!(writes(&a).is_empty(), "never sent again");
    assert!(
        writes(&place_after(&mut e, 2500.)).is_empty(),
        "still unproven"
    );
    a.iter()
        .filter_map(|action| match action {
            Action::SetTimer { timer, at_ms } if *at_ms == 3000. => Some((*timer, *at_ms)),
            _ => None,
        })
        .find(|(timer, at_ms)| {
            // The account poll resumes at the same instant; the order read is the other timer.
            let a = at(&mut e, *at_ms, Event::TimerFired { timer: *timer });
            let read = open_order_reads(&a);
            if let Some(read) = read.first() {
                reply(&mut e, 3001., read, 200, NO_ORDERS);
            }
            !read.is_empty()
        })
        .expect("read back when the pause ends, not at the signature's expiry");
    assert_eq!(writes(&place_after(&mut e, 3002.)).len(), 1);
}

#[test]
fn an_unanswered_leg_seen_on_the_private_stream_stops_blocking_at_once() {
    for frame_first in [false, true] {
        let (mut e, socket) = armed_engine("OneWay");
        let request = part_way(&mut e, 3, 1);
        let mut row = live_row("landed");
        row["clOrdID"] = json!("leg-1");
        let text = json!({"type":"incremental","timestamp":2_000_000_000_u64,"orders_p":[row]})
            .to_string();
        let frame = |e: &mut Engine<PhemexPerpetuals>, now| {
            at(
                e,
                now,
                Event::WsMessage {
                    socket,
                    text: &text,
                },
            )
        };
        if frame_first {
            frame(&mut e, 1500.);
        }
        let failed = at(
            &mut e,
            2000.,
            Event::HttpFailed {
                request: request.id,
                error: "transport timeout",
            },
        );
        assert_eq!(tally(failure(&failed)), (1, 1, 1));
        let read = if frame_first {
            open_order_reads(&failed)
        } else {
            assert!(open_order_reads(&failed).is_empty(), "it may still land");
            open_order_reads(&frame(&mut e, 2001.))
        };
        assert_eq!(
            read.len(),
            1,
            "the order is in view, so it is read back now"
        );
        assert!(writes(&place_after(&mut e, 2002.)).is_empty());
        let list = rows(vec![rest_row("landed", "leg-1"), rest_row("id-0", "leg-0")]);
        reply(&mut e, 2003., &read[0], 200, &list);
        assert_eq!(writes(&place_after(&mut e, 2004.)).len(), 1);
    }
}

use safe_cex_engine::test_support::{LADDER, interrupted};
/// `command` comes with the 70th order: the first 61 go without a wait.
fn interrupted_ladder(
    command: safe_cex_engine::Command,
    between: bool,
) -> safe_cex_engine::test_support::Interrupted {
    let mut e = rejection_engine(vec![]);
    let orders = ladder(200);
    interrupted(
        &mut e.inner,
        1000.,
        orders,
        vec![(70, command)],
        between,
        |r, n| {
            if r.method == safe_cex_engine::Method::Delete {
                let ids = p(r, "orderID").unwrap();
                let rows: Vec<_> = (ids.split(','))
                    .map(|id| json!({"orderID":id,"ordStatus":"Canceled","bizError":0}))
                    .collect();
                return Some(json!({"code":0,"data":rows}).to_string());
            }
            (r.url.contains("/g-orders/create")).then(|| ack(r, &format!("id-{n}")).to_string())
        },
    )
}

/// TEAL-1219: a symbol's cancel ends a long scaled order at once; only its leg in flight goes first.
#[test]
fn a_symbol_cancel_ends_a_long_scaled_order_at_once() {
    for between in [false, true] {
        let cancel = safe_cex_engine::Command::CancelSymbolOrders {
            command: 2,
            symbol: "BTCUSDT".into(),
        };
        let run = interrupted_ladder(cancel, between);
        let (placed, words) = run.stopped(LADDER);
        assert_eq!(placed, 70, "{words}");
        assert!(
            words.contains("weren’t sent because you cancelled the orders"),
            "{words}"
        );
        let outcome = run.result(LADDER).as_ref().unwrap_err().outcome;
        assert_ne!(outcome, Some(safe_cex_engine::Outcome::Unknown));
        assert_eq!(run.count("/g-orders/create"), 70);
        run.follows_at_once(70, "Delete");
        run.succeeded(2);
    }
}

/// TEAL-1219: closing positions never waits behind a long scaled order, which goes on after it.
#[test]
fn a_close_goes_ahead_of_a_long_scaled_order() {
    for between in [false, true] {
        let close = safe_cex_engine::Command::PlaceOrders {
            command: 2,
            orders: ["close-1", "close-2"]
                .map(|id| PlaceOrderOpts {
                    kind: OrderType::Market,
                    price: None,
                    ..opts(id)
                })
                .to_vec(),
        };
        let run = interrupted_ladder(close, between);
        run.close_goes_first(70, "Market");
        run.succeeded(2);
        run.succeeded(LADDER);
    }
}
