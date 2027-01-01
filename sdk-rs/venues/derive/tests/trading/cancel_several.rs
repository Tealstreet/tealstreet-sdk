//! TEAL-1306: every order of a cancel request gets its own cancel and its own result. One
//! that is missing or refused stops no other; a rate limit, a login or key problem or no
//! connection does, and the remaining orders are not sent.
use super::*;
use safe_cex_engine::model::{CancelOrderRef, Order};
use safe_cex_engine::{ErrorKind, VenueError};

const IDS: [&str; 3] = ["o-1", "o-2", "o-3"];

/// The answer to one order's cancel.
#[derive(Clone, Copy)]
enum Answer {
    Accepted,
    Reply(u16, &'static str),
    Lost,
}
const REFUSED: Answer = Answer::Reply(
    200,
    r#"{"error":{"code":11021,"message":"Instrument is not live"}}"#,
);

/// Three orders rest on ETH.
fn resting() -> Harness {
    let mut h = Harness::new();
    h.command(Command::PlaceOrders {
        command: 1,
        orders: vec![opts(serde_json::json!({
            "symbol":"ETHUSDC","type":"limit","side":"buy","amount":0.5,"price":2900.5
        }))],
    });
    let request = h.take("/private/order");
    h.answer(&request, 200, PLACED);
    let row = h.e.store().order("o-7").unwrap().clone();
    h.e.store_mut().set_orders(
        IDS.iter()
            .map(|id| Order {
                id: (*id).into(),
                ..row.clone()
            })
            .collect(),
    );
    h
}

/// Answers every cancel until the command ends; returns the orders sent, in order.
fn settle(h: &mut Harness, mut answer: impl FnMut(&str) -> Answer) -> Vec<String> {
    let mut sent = Vec::new();
    while let Some(at) = h
        .requests
        .iter()
        .position(|r| r.url.contains("/private/cancel"))
    {
        let request = h.requests.remove(at);
        let body: serde_json::Value =
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        let id = body["order_id"].as_str().unwrap().to_owned();
        match answer(&id) {
            Answer::Accepted => h.answer(&request, 200, r#"{"result":{"order_id":"x"}}"#),
            Answer::Reply(status, body) => h.answer(&request, status, body),
            Answer::Lost => {
                h.e.handle(
                    NOW,
                    Event::HttpFailed {
                        request: request.id,
                        error: "connection reset",
                    },
                );
                h.collect();
            }
        }
        sent.push(id);
    }
    sent
}

fn cancel(h: &mut Harness, ids: &[&str]) {
    h.command(Command::CancelOrders {
        command: 2,
        ids: ids.iter().map(|id| (*id).into()).collect(),
    });
}

fn terminals(h: &Harness) -> usize {
    h.actions
        .iter()
        .filter(|a| {
            matches!(
                a,
                Action::Notice(
                    Notice::CommandDone { command: 2, .. }
                        | Notice::CommandFailed { command: 2, .. }
                )
            )
        })
        .count()
}

fn statuses(error: &VenueError) -> Vec<String> {
    let rows = serde_json::to_value(error.elements.as_ref().unwrap()).unwrap();
    rows.as_array()
        .unwrap()
        .iter()
        .enumerate()
        .map(|(index, row)| {
            assert_eq!(row["index"], index, "the caller's order");
            row["status"].as_str().unwrap().to_owned()
        })
        .collect()
}

#[test]
fn a_missing_order_in_any_place_blocks_no_other() {
    for at in 0..=3 {
        for named in [false, true] {
            let mut h = resting();
            let mut ids = IDS.to_vec();
            ids.insert(at, "gone");
            if named {
                h.command(Command::CancelOrdersWithSymbols {
                    command: 2,
                    orders: ids
                        .iter()
                        .map(|id| CancelOrderRef {
                            id: (*id).into(),
                            symbol: "ETHUSDC".into(),
                        })
                        .collect(),
                    own_orders: false,
                });
            } else {
                cancel(&mut h, &ids);
            }
            assert_eq!(settle(&mut h, |_| Answer::Accepted), IDS);
            let error = h.failed(2).unwrap();
            assert_eq!(terminals(&h), 1);
            assert_eq!(error.outcome, None, "cancelled and not sent: a partial");
            let mut expected = ["applied"; 4];
            expected[at] = "notSent";
            assert_eq!(statuses(error), expected);
            assert_eq!(
                error.message,
                "Order gone isn’t in your open orders list, so nothing was sent for it."
            );
            assert!(IDS.iter().all(|id| h.e.store().order(id).is_none()));
        }
    }
}

#[test]
fn a_refused_cancel_in_any_place_stops_no_other() {
    for at in 0..3 {
        let mut h = resting();
        cancel(&mut h, &IDS);
        let sent = settle(&mut h, |id| {
            if id == IDS[at] {
                REFUSED
            } else {
                Answer::Accepted
            }
        });
        assert_eq!(sent, IDS);
        let error = h.failed(2).unwrap();
        assert_eq!(terminals(&h), 1);
        assert_eq!(error.outcome, None);
        let mut expected = ["applied"; 3];
        expected[at] = "notSent";
        assert_eq!(statuses(error), expected);
        assert!(
            error.message.starts_with(
                "The cancel of your ETHUSDC order was refused, so it may still be open: "
            ),
            "{}",
            error.message
        );
        assert!(error.message.contains("Instrument is not live"));
        assert!(h.e.store().order(IDS[at]).is_some());
    }
}

/// A rate limit, a login problem or no connection would meet the next cancel too.
#[test]
fn a_problem_of_the_whole_account_stops_the_rest_unsent() {
    let limited = r#"{"error":{"code":-32000,"message":"Rate limit exceeded"}}"#;
    let expired = r#"{"error":{"code":14030,"message":"Session key expired"}}"#;
    for (answer, status, kind) in [
        (
            Answer::Reply(200, limited),
            "notSent",
            ErrorKind::RateLimited,
        ),
        (
            Answer::Reply(429, limited),
            "unknown",
            ErrorKind::RateLimited,
        ),
        (
            Answer::Reply(200, expired),
            "notSent",
            ErrorKind::AuthExpired,
        ),
        (Answer::Lost, "unknown", ErrorKind::Network),
        (
            Answer::Reply(502, "bad gateway"),
            "unknown",
            ErrorKind::VenueUnavailable,
        ),
    ] {
        for at in 0..3 {
            let mut h = resting();
            cancel(&mut h, &["o-1", "o-2", "o-3", "gone"]);
            let sent = settle(&mut h, |id| {
                if id == IDS[at] {
                    answer
                } else {
                    Answer::Accepted
                }
            });
            assert_eq!(sent, IDS[..=at], "nothing after it, nothing twice");
            let error = h.failed(2).unwrap();
            assert_eq!(terminals(&h), 1);
            assert_eq!(error.kind, Some(kind), "{}", error.message);
            let mut expected = vec!["notSent"; 4];
            expected[..at].fill("applied");
            expected[at] = status;
            assert_eq!(statuses(error), expected);
            let whole = if status == "unknown" {
                Some(Outcome::Unknown)
            } else {
                None
            };
            assert_eq!(error.outcome, whole, "{}", error.message);
            let left = 2 - at;
            if left > 0 {
                let unsent = if left == 1 {
                    "The cancel of your ETHUSDC order was not sent, so it may still be open"
                } else {
                    "The cancel of 2 of your ETHUSDC orders was not sent, so they may still be open"
                };
                assert!(error.message.contains(unsent), "{}", error.message);
            }
            assert!(
                error
                    .message
                    .contains("Order gone isn’t in your open orders list"),
                "{}",
                error.message
            );
            assert!(h.e.store().order(IDS[at]).is_some());
        }
    }
}

#[test]
fn orders_that_are_all_missing_are_each_named_and_nothing_is_sent() {
    let mut h = resting();
    cancel(&mut h, &["a", "b", "c", "d", "e"]);
    assert!(settle(&mut h, |_| Answer::Accepted).is_empty());
    let error = h.failed(2).unwrap();
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert_eq!(statuses(error), ["notSent"; 5]);
    assert_eq!(
        error.message,
        "5 orders aren’t in your open orders list, so nothing was sent for them: a, b, c, 2 more."
    );
}

#[test]
fn every_order_cancelled_is_one_success() {
    let mut h = resting();
    cancel(&mut h, &IDS);
    assert_eq!(settle(&mut h, |_| Answer::Accepted), IDS);
    assert_eq!(h.done(2), Some("[]"));
    assert_eq!(terminals(&h), 1);
}

/// A list read that dropped a resting order is no proof that it ended.
#[test]
fn an_order_an_out_of_date_list_dropped_still_gets_its_cancel() {
    let mut h = resting();
    let rows = h.e.store().orders().to_vec();
    h.e.store_mut().set_orders(rows[..2].to_vec());
    cancel(&mut h, &IDS);
    assert_eq!(settle(&mut h, |_| Answer::Accepted), IDS);
    assert_eq!(h.done(2), Some("[]"));
}

/// The ID stays taken between two parts.
#[test]
fn a_second_command_cannot_reuse_the_id_of_a_running_cancel() {
    let mut h = resting();
    cancel(&mut h, &IDS);
    let request = h.take("/private/cancel");
    h.e.handle(
        NOW,
        Event::HttpResponse {
            request: request.id,
            response: Response {
                status: 200,
                headers: "",
                body: r#"{"result":{"order_id":"x"}}"#,
            },
        },
    );
    h.e.handle(
        NOW,
        Event::Command(Command::CancelOrders {
            command: 2,
            ids: vec!["o-1".into(), "o-3".into()],
        }),
    );
    h.collect();
    assert_eq!(settle(&mut h, |_| Answer::Accepted), ["o-2", "o-3"]);
    assert_eq!(terminals(&h), 1);
}

/// The host's send authority (TEAL-872) covers every part, not only the first.
#[test]
fn a_part_is_never_sent_once_the_host_took_its_authority_back() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut h = resting();
    let live = std::sync::Arc::new(AtomicBool::new(true));
    let own = live.clone();
    assert!(h.e.set_command_authority(
        NOW,
        2,
        std::sync::Arc::new(move || {
            own.load(Ordering::SeqCst)
                .then(|| Box::new(()) as safe_cex_engine::engine::AuthorityGuard)
        }),
    ));
    cancel(&mut h, &IDS);
    let sent = settle(&mut h, |_| {
        live.store(false, Ordering::SeqCst);
        Answer::Accepted
    });
    assert_eq!(sent, ["o-1"]);
    let error = h.failed(2).unwrap();
    assert_eq!(statuses(error), ["applied", "notSent", "notSent"]);
    assert_eq!(terminals(&h), 1);
}

fn accept_without_draining(h: &mut Harness) {
    let request = h.take("/private/cancel");
    h.e.handle(
        NOW,
        Event::HttpResponse {
            request: request.id,
            response: Response {
                status: 200,
                headers: "",
                body: r#"{"result":{"order_id":"x"}}"#,
            },
        },
    );
}

/// A host that clears the authority between two parts ended the command (TEAL-872).
#[test]
fn a_part_is_never_sent_once_the_host_cleared_the_authority() {
    let mut h = resting();
    assert!(h.e.set_command_authority(
        NOW,
        2,
        std::sync::Arc::new(|| Some(Box::new(()) as safe_cex_engine::engine::AuthorityGuard)),
    ));
    cancel(&mut h, &IDS);
    accept_without_draining(&mut h);
    h.e.clear_command_authority(2);
    h.collect();
    assert!(settle(&mut h, |_| Answer::Accepted).is_empty());
    let error = h.failed(2).unwrap();
    assert_eq!(statuses(error), ["applied", "notSent", "notSent"]);
    assert_eq!(terminals(&h), 1);
}

/// Derive sends one command at a time: an order an earlier cancel ended meanwhile is
/// missing by its turn, and stops no other.
#[test]
fn an_order_an_earlier_cancel_ended_stops_no_other() {
    let mut h = resting();
    h.command(Command::CancelOrders {
        command: 3,
        ids: vec!["o-2".into()],
    });
    cancel(&mut h, &IDS);
    assert_eq!(settle(&mut h, |_| Answer::Accepted), ["o-2", "o-1", "o-3"]);
    assert_eq!(h.done(3), Some("[]"));
    assert_eq!(
        statuses(h.failed(2).unwrap()),
        ["applied", "notSent", "applied"]
    );
}
