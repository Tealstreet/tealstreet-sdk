//! TEALSTREET-NEXT-ENG: queue time must not consume an amend's fresh-read budget.
mod support;

use safe_cex_engine::request_context::{Claim, HttpAction, Prepared};
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Notice, Outcome};
use safe_cex_venue_hyperliquid::Hyperliquid;
use support::*;

const NOW: f64 = 2000.;
const ACK: &str =
    r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":900}}]}}}"#;
const SIZING: &str = r#"{"status":"order","order":{"order":{"coin":"BTC","oid":9,"side":"B","limitPx":"90","origSz":"1","sz":"1","reduceOnly":false,"orderType":"Limit","isTrigger":false,"isPositionTpsl":false,"children":[]},"status":"open"}}"#;

fn writes(actions: &[Action]) -> Vec<&HttpRequest> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => Some(r),
            _ => None,
        })
        .collect()
}

fn queued(
    timeout: u32,
) -> (
    Engine<Hyperliquid>,
    HttpRequest,
    Vec<Action>,
    safe_cex_engine::SocketId,
) {
    let (mut e, socket) = ready("disabled");
    subscribe_amend_quote(&mut e, socket, 1500.);
    message(
        &mut e,
        socket,
        1500.,
        r#"{"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":9,"side":"B","limitPx":"90","origSz":"1","sz":"1","reduceOnly":false,"orderType":"Limit","tif":"Gtc"},"status":"open"}]}"#,
    );
    e.drain_actions().for_each(drop);
    e.handle_command(
        NOW,
        Command::PlaceOrders {
            command: 1,
            orders: vec![
                serde_json::from_str(
                    r#"{"symbol":"ETH-PERP","type":"limit","side":"buy","price":190,"amount":1}"#,
                )
                .unwrap(),
            ],
        },
        Some(20_000),
    )
    .unwrap();
    let actions = prepared_now(&mut e);
    let leader = writes(&actions)[0].clone();
    e.handle_command(
        NOW + 1.,
        Command::AmendOrder {
            command: 2,
            id: "9".into(),
            price: Some(80.),
            amount: None,
        },
        Some(timeout),
    )
    .unwrap();
    let actions = prepared_now(&mut e);
    assert!(writes(&actions).is_empty());
    (e, leader, actions, socket)
}

#[test]
fn an_amend_gets_its_read_budget_when_the_prior_write_finishes() {
    let (mut e, leader, _, socket) = queued(20_000);
    amend_quote(&mut e, socket, NOW + 5500.);
    e.handle(
        NOW + 5500.,
        Event::HttpResponse {
            request: leader.id,
            response: safe_cex_engine::Response {
                status: 200,
                headers: "",
                body: ACK,
            },
        },
    );
    let actions = prepared_now(&mut e);
    // A successor leaving another owner's callback defers its read by one engine turn.
    let actions = advance_packet_timers(&mut e, actions, NOW + 5501.);
    let sizing = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if kind(r) == "orderStatus" => Some(r),
            _ => None,
        })
        .unwrap_or_else(|| {
            panic!("an eligible queued amend must start sizing immediately: {actions:?}")
        });
    answer_order_status(&mut e, sizing);
    let actions = prepared_now(&mut e);
    let sent = writes(&actions);
    assert_eq!(sent.len(), 1, "fresh sizing releases one amend promptly");
    let body: serde_json::Value = serde_json::from_str(sent[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["action"]["type"], "batchModify");
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 2, .. })))
    );
}

#[test]
fn queued_time_preserves_the_read_budget_but_cannot_extend_the_caller_deadline() {
    for (caller_wait, read_wait, sends) in [
        (20_000, 4999., true),
        (20_000, 5000., false),
        (7000, 1500., true),
        (7000, 1501., false),
    ] {
        let (mut e, leader, _, socket) = queued(caller_wait);
        amend_quote(&mut e, socket, NOW + 5500.);
        e.handle(
            NOW + 5500.,
            Event::HttpResponse {
                request: leader.id,
                response: safe_cex_engine::Response {
                    status: 200,
                    headers: "",
                    body: ACK,
                },
            },
        );
        let actions = prepared_now(&mut e);
        let actions = advance_packet_timers(&mut e, actions, NOW + 5501.);
        let sizing = actions
            .iter()
            .find_map(|a| match a {
                Action::Http(r) if kind(r) == "orderStatus" => Some(r),
                _ => None,
            })
            .expect("queued amend starts sizing");
        // A fresh quote keeps quote headroom from masking the deadline assertion.
        amend_quote(&mut e, socket, NOW + 5500. + read_wait);
        // Deliver the response before the due timer to check the absolute bound too.
        e.handle(
            NOW + 5500. + read_wait,
            Event::HttpResponse {
                request: sizing.id,
                response: safe_cex_engine::Response {
                    status: 200,
                    headers: "",
                    body: SIZING,
                },
            },
        );
        support::answer_listing(&mut e, "9", 1., 1.);
        let actions = prepared_now(&mut e);
        assert_eq!(
            writes(&actions).len(),
            usize::from(sends),
            "caller={caller_wait}, read={read_wait}"
        );
        if !sends {
            assert!(actions.iter().any(|a| matches!(a,
                Action::Notice(Notice::CommandFailed { command: 2, error })
                    if error.outcome == Some(Outcome::NotSent)
                        && error.kind == Some(safe_cex_engine::ErrorKind::Timeout)
            )));
        }
    }
}

#[test]
fn a_queued_modify_cannot_claim_after_its_read_budget_ends() {
    for (claim_at, sends) in [(10_499., true), (10_500., false)] {
        let (mut e, leader, _, socket) = queued(20_000);
        amend_quote(&mut e, socket, NOW + 5500.);
        e.handle(
            NOW + 5500.,
            Event::HttpResponse {
                request: leader.id,
                response: safe_cex_engine::Response {
                    status: 200,
                    headers: "",
                    body: ACK,
                },
            },
        );
        let actions = prepared_now(&mut e);
        let actions = advance_packet_timers(&mut e, actions, NOW + 5501.);
        let sizing = actions
            .iter()
            .find_map(|a| match a {
                Action::Http(r) if kind(r) == "orderStatus" => Some(r),
                _ => None,
            })
            .unwrap();
        answer_order_status(&mut e, sizing);
        let preparation = e
            .drain_actions()
            .find_map(|a| match a {
                Action::ManagedHttp(a) => match *a {
                    HttpAction::Prepare {
                        preparation,
                        request,
                        ..
                    } if request.url.ends_with("/exchange") => Some(preparation),
                    _ => None,
                },
                _ => None,
            })
            .expect("prepared modify");
        e.http_prepared(
            NOW + 5501.,
            preparation,
            Prepared {
                id: preparation.attempt().request.0,
                expires_at: None,
            },
        );
        let permit = e
            .drain_actions()
            .find_map(|a| match a {
                Action::ManagedHttp(a) => match *a {
                    HttpAction::Bind { permit, .. } => Some(permit),
                    _ => None,
                },
                _ => None,
            })
            .expect("bound modify");
        assert_eq!(
            matches!(e.claim_http(NOW + claim_at, permit), Ok(Claim::Released(_))),
            sends
        );
        let actions = prepared_now(&mut e);
        assert!(
            writes(&actions).is_empty(),
            "nothing is retried after a claim"
        );
        if !sends {
            assert!(actions.iter().any(|a| matches!(a,
                Action::Notice(Notice::CommandFailed { command: 2, error })
                    if error.outcome == Some(Outcome::NotSent)
            )));
        }
    }
}

#[test]
fn a_queued_amend_still_expires_at_its_shorter_caller_deadline() {
    for wait in [1000, 20_000] {
        let (mut e, leader, actions, _) = queued(wait);
        let deadline = NOW + 1. + f64::from(wait);
        let timer = actions
            .iter()
            .find_map(|a| match a {
                Action::SetTimer { timer, at_ms } if *at_ms == deadline => Some(*timer),
                _ => None,
            })
            .unwrap();
        e.handle(deadline, Event::TimerFired { timer });
        let actions = prepared_now(&mut e);
        assert!(actions.iter().any(|a| matches!(a,
            Action::Notice(Notice::CommandFailed { command: 2, error })
                if error.outcome == Some(Outcome::NotSent)
                    && error.kind == Some(safe_cex_engine::ErrorKind::Timeout)
                    && error.message.contains("nothing was sent")
                    && serde_json::to_value(error).unwrap()["amendTarget"] == serde_json::json!({
                        "orderType": "limit", "reduceOnly": false, "market": "perp"
                    })
        )));
        reply(&mut e, &leader, 200, ACK);
        let actions = prepared_now(&mut e);
        assert!(writes(&actions).is_empty());
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Http(r) if kind(r) == "orderStatus"))
        );
    }
}
