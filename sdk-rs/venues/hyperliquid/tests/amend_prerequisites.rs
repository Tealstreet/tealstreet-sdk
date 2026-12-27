//! Real native account/signing setup and captured HTTP/timer bindings; default CI target.
mod support;
use safe_cex_engine::model::{OrderStatus, OrderType};
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Notice, Outcome, SocketId};
use safe_cex_venue_hyperliquid::{Hyperliquid, Options};
use serde_json::Value;
use support::*;

const NOW: f64 = 2000.;
const OWNER: u32 = 90;
const ACCOUNT: &str = "0x14791697260e4c9a71f18484c9f997b308e59325";
const CANCEL_ACK: &str =
    r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#;
const RESTING_ACK: &str =
    r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":12}}]}}}"#;
fn boot(approved: bool) -> (Engine<Hyperliquid>, SocketId, Vec<HttpRequest>) {
    let mut e = private_engine(
        Options {
            application_id: Some(ACCOUNT.into()),
            ..Options::default()
        },
        TEST_SECRET.into(),
        false,
    );
    e.start(1000.);
    let mut socket = None;
    let mut held = Vec::new();
    for _ in 0..30 {
        let actions = prepared_now(&mut e);
        if actions.is_empty() {
            break;
        }
        for action in actions {
            match action {
                Action::Http(r) => {
                    if !approved && kind(&r) == "maxBuilderFee" {
                        held.push(r);
                        continue;
                    }
                    let response = match kind(&r).as_str() {
                        "metaAndAssetCtxs" => META,
                        "perpDexs" => "[null]",
                        "userAbstraction" => "\"disabled\"",
                        "clearinghouseState" => STATE,
                        "frontendOpenOrders" => "[]",
                        "userFees" => r#"{"userCrossRate":"0.00045","userAddRate":"0.00015"}"#,
                        "maxBuilderFee" => "30",
                        "referral" => r#"{"referredBy":null}"#,
                        other => panic!("unexpected startup read {other}"),
                    };
                    reply(&mut e, &r, 200, response);
                }
                Action::WsConnect { socket: id, .. } => {
                    socket = Some(id);
                    e.handle(1000., Event::WsOpened { socket: id });
                }
                _ => {}
            }
        }
    }
    assert!(e.store().loaded().markets && e.store().loaded().orders);
    let socket = socket.expect("real managed private socket");
    message(
        &mut e,
        socket,
        1500.,
        r#"{"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":9,"side":"A","limitPx":"120","triggerPx":"120","origSz":"0","sz":"0","reduceOnly":true,"orderType":"Take Profit Market","children":[],"isPositionTpsl":true},"status":"open"}]}"#,
    );
    fresh_mark(&mut e, socket, NOW);
    e.drain_actions().for_each(drop);
    assert_eq!(e.store().order("9").unwrap().kind, OrderType::TakeProfit);
    (e, socket, held)
}

/// Makes oid 9 an opening sell limit at 110: the amend to 75 crosses the 100 mid, so it is a
/// cancel-then-replace, the only amend still gated on the approval (TEAL-950).
fn make_opening(e: &mut Engine<Hyperliquid>, socket: SocketId) {
    message(
        e,
        socket,
        1501.,
        r#"{"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":9,"side":"A","limitPx":"110","origSz":"1","sz":"1","reduceOnly":false,"orderType":"Limit"},"status":"open"}]}"#,
    );
    e.drain_actions().for_each(drop);
    assert_eq!(e.store().order("9").unwrap().kind, OrderType::Limit);
    assert!(!e.store().order("9").unwrap().reduce_only);
}
fn boot_opening(approved: bool) -> (Engine<Hyperliquid>, Vec<HttpRequest>) {
    let (mut e, socket, held) = boot(approved);
    make_opening(&mut e, socket);
    (e, held)
}
fn begin_amend(e: &mut Engine<Hyperliquid>) -> Vec<Action> {
    e.handle(
        NOW,
        Event::Command(Command::AmendOrder {
            command: OWNER,
            id: "9".into(),
            price: Some(75.),
            amount: None,
        }),
    );
    prepared_now(e)
}
fn cancel_protection(approved: bool) -> (Engine<Hyperliquid>, HttpRequest, Vec<HttpRequest>) {
    let (mut e, _, held) = boot(approved);
    let actions = begin_amend(&mut e);
    let reads: Vec<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Http(r) => Some(r),
            _ => None,
        })
        .collect();
    assert_eq!(reads.len(), 1, "one fresh sizing read before any cancel");
    assert_eq!(kind(reads[0]), "orderStatus");
    assert_eq!(e.store().order("9").unwrap().status, OrderStatus::Open);
    answer_order_status(&mut e, reads[0]);
    let actions = prepared_now(&mut e);
    let cancel = actions
        .into_iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => Some(r),
            _ => None,
        })
        .expect("cancel after fresh sizing");
    assert_eq!(body(&cancel)["action"]["type"], "cancel");
    (e, cancel, held)
}
fn body(request: &HttpRequest) -> Value {
    serde_json::from_str(request.body.as_deref().unwrap()).unwrap()
}
fn replacement(e: &mut Engine<Hyperliquid>, cancel: &HttpRequest) -> HttpRequest {
    reply(e, cancel, 200, CANCEL_ACK);
    let actions = prepared_now(e);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/info"))),
        "no optional approval read after removing protection"
    );
    assert!(!actions.iter().any(|a| matches!(a, Action::SetTimer { at_ms, .. } if *at_ms >= NOW + 8000. && *at_ms <= NOW + 8001.)), "no optional eight-second fee wait after removing protection");
    let actions = advance_packet_timers(e, actions, NOW + 334.);
    let writes: Vec<_> = actions
        .into_iter()
        .filter_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => Some(r),
            _ => None,
        })
        .collect();
    assert_eq!(
        writes.len(),
        1,
        "normal 334ms mutation pacing releases replacement"
    );
    writes.into_iter().next().unwrap()
}

/// Begins and sizes the amend of an unconfirmed account. Its own approval read goes
/// out beside the sizing read, and nothing is cancelled while it is out.
fn amend_parked_on_approval(e: &mut Engine<Hyperliquid>) -> (HttpRequest, Vec<Action>) {
    let actions = begin_amend(e);
    let read = |kind_name: &str| {
        actions
            .iter()
            .find_map(|a| match a {
                Action::Http(r) if kind(r) == kind_name => Some(r.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{kind_name} read"))
    };
    let (sizing, approval) = (read("orderStatus"), read("maxBuilderFee"));
    answer_order_status(e, &sizing);
    let parked = prepared_now(e);
    assert!(
        !parked
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange"))),
        "nothing is cancelled before the approval is confirmed"
    );
    (approval, parked)
}
fn owner_failure(actions: &[Action]) -> Option<&safe_cex_engine::VenueError> {
    actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed {
            command: OWNER,
            error,
        }) => Some(error),
        _ => None,
    })
}

// TEAL-950 replaced `unknown_builder_uses_the_fallback_without_waiting_after_cancel` and
// `a_late_approval_cannot_change_this_amend_but_stays_cached_for_the_next_order`: every
// replacement now carries the builder, so the amend confirms the approval before cancelling.
#[test]
fn an_unconfirmed_approval_is_re_read_before_the_cancel_and_the_replacement_carries_the_builder() {
    let (mut e, held) = boot_opening(false);
    assert_eq!(held.len(), 1, "account startup already warms approval");
    let (read, _) = amend_parked_on_approval(&mut e);
    reply(&mut e, &read, 200, "30");
    let cancel = prepared_now(&mut e)
        .into_iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => Some(r),
            _ => None,
        })
        .expect("cancel once approved");
    assert_eq!(body(&cancel)["action"]["type"], "cancel");
    let order = replacement(&mut e, &cancel);
    assert_eq!(body(&order)["action"]["builder"]["f"], 10);
    assert_eq!(body(&order)["action"]["orders"][0]["p"], "75");
    assert_eq!(body(&order)["action"]["orders"][0]["r"], false);
    reply(&mut e, &order, 200, RESTING_ACK);
    let actions = prepared_now(&mut e);
    assert!(owner_failure(&actions).is_none(), "{actions:?}");
    assert!(actions.iter().any(|a| matches!(
        a,
        Action::Notice(Notice::CommandDone { command: OWNER, .. })
    )));
}

#[test]
fn an_unapproved_account_s_amend_is_refused_before_anything_is_cancelled() {
    for answer in [Some("0"), None] {
        let (mut e, _) = boot_opening(false);
        let (read, parked) = amend_parked_on_approval(&mut e);
        let actions = match answer {
            Some(body) => {
                reply(&mut e, &read, 200, body);
                prepared_now(&mut e)
            }
            // Unanswered: the amend's own five-second bound ends the wait.
            None => advance_packet_timers(&mut e, parked, NOW + 5000.),
        };
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange"))),
            "{answer:?}: no cancel"
        );
        let error = owner_failure(&actions).unwrap_or_else(|| panic!("{answer:?}: {actions:?}"));
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{answer:?}");
        // The approval wait ends before the amend's own bound, so an unanswered read
        // still refuses with its own reason rather than as an expired amend.
        assert!(
            error
                .message
                .contains("builder fee approval is not confirmed"),
            "{answer:?}: {}",
            error.message
        );
        assert_eq!(e.store().order("9").unwrap().status, OrderStatus::Open);
    }
}

#[test]
fn a_venue_builder_refusal_makes_the_next_cancel_then_replace_re_read_the_approval() {
    let (mut e, socket, _) = boot(true);
    make_opening(&mut e, socket);
    let order: safe_cex_engine::model::PlaceOrderOpts = serde_json::from_str(
        r#"{"symbol":"BTC-PERP","type":"limit","side":"buy","price":90,"amount":1}"#,
    )
    .unwrap();
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: vec![order],
        }),
    );
    let placed = prepared_now(&mut e);
    let write = advance_packet_timers(&mut e, placed, NOW + 1000.)
        .into_iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => Some(r),
            _ => None,
        })
        .expect("the placement");
    assert_eq!(body(&write)["action"]["builder"]["f"], 10);
    reply(
        &mut e,
        &write,
        200,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Builder fee has not been approved."}]}}}"#,
    );
    prepared_now(&mut e);
    // The startup read said approved; the venue's refusal says otherwise, so the amend
    // asks again before cancelling anything.
    let (approval, _) = amend_parked_on_approval(&mut e);
    assert_eq!(kind(&approval), "maxBuilderFee");
}

#[test]
fn cached_approval_is_used_without_another_read() {
    let (mut e, cancel, held) = cancel_protection(true);
    assert!(held.is_empty());
    let order = replacement(&mut e, &cancel);
    assert_eq!(body(&order)["action"]["builder"]["f"], 10);
    assert_eq!(
        body(&order)["action"]["builder"]["b"],
        "0xea629e1e8534b82f704a818643f2daf38cb7fd4d"
    );
}

#[test]
fn an_unanswered_sizing_read_refuses_before_cancel_within_five_seconds() {
    let (mut e, _, _) = boot(true);
    let actions = begin_amend(&mut e);
    let timer = actions
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == NOW + 5000. => Some(*timer),
            _ => None,
        })
        .expect("bounded sizing read");
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
    );
    e.handle(NOW + 5000., Event::TimerFired { timer });
    let actions = prepared_now(&mut e);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
    );
    let terminal: Vec<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::CommandFailed {
                command: OWNER,
                error,
            }) => Some(error),
            _ => None,
        })
        .collect();
    assert_eq!(terminal.len(), 1);
    assert_eq!(terminal[0].outcome, Some(Outcome::NotSent));
    assert_eq!(e.store().order("9").unwrap().status, OrderStatus::Open);
}

#[test]
fn review_3098_sizing_response_at_4999ms_still_cancels() {
    review_sizing_receipt_deadline(4999.0, true);
}
#[test]
fn review_3098_sizing_response_after_5s_cannot_beat_the_due_timer() {
    review_sizing_receipt_deadline(5001.0, false);
}
fn review_sizing_receipt_deadline(delay: f64, may_cancel: bool) {
    let (mut e, _, _) = boot(true);
    let issued = begin_amend(&mut e);
    let read = issued
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if kind(r) == "orderStatus" => Some(r),
            _ => None,
        })
        .unwrap();
    assert!(
        issued
            .iter()
            .any(|a| matches!(a, Action::SetTimer { at_ms, .. } if *at_ms == NOW + 5000.))
    );
    e.handle(NOW + delay, Event::HttpResponse {
        request: read.id,
        response: safe_cex_engine::Response {
            status: 200, headers: "",
            body: r#"{"status":"order","order":{"order":{"coin":"BTC","oid":9,"side":"A","limitPx":"120","triggerPx":"120","origSz":"0","sz":"0","reduceOnly":true,"orderType":"Take Profit Market","children":[],"isPositionTpsl":true},"status":"open"}}"#,
        },
    });
    let actions = prepared_now(&mut e);
    let cancel = actions
        .iter()
        .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")));
    assert_eq!(
        cancel, may_cancel,
        "five-second pre-cancel deadline must hold regardless of callback ordering"
    );
    if !may_cancel {
        assert_eq!(e.store().order("9").unwrap().status, OrderStatus::Open);
        assert!(actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: OWNER, error }) if error.outcome == Some(Outcome::NotSent))));
    }
}

#[test]
// TEAL-950: an approved account now; an unconfirmed one re-reads first
// (`an_unconfirmed_approval_is_re_read_before_the_cancel_and_the_replacement_carries_the_builder`).
fn review_3098_approved_fee_does_not_wait_for_any_amend_kind_or_partial_fill() {
    // A limit moved to where it may execute (below the 100 mid) keeps cancel-then-replace.
    for (kind, old_price, new_price, native) in [
        (OrderType::Limit, 110., 95., "Limit"),
        (OrderType::StopLoss, 80., 75., "Stop Market"),
        (OrderType::TakeProfit, 120., 125., "Take Profit Market"),
    ] {
        let (mut e, socket, _) = boot(true);
        message(
            &mut e,
            socket,
            1501.,
            &format!(
                r#"{{"channel":"orderUpdates","data":[{{"order":{{"coin":"BTC","oid":9,"side":"A","limitPx":"{old_price}","triggerPx":"{old_price}","origSz":"2","sz":"1","reduceOnly":true,"orderType":"{native}"}},"status":"open"}}]}}"#
            ),
        );
        e.drain_actions().for_each(drop);
        assert_eq!(e.store().order("9").unwrap().kind, kind);
        assert_eq!(e.store().order("9").unwrap().filled, 1.);
        e.handle(
            NOW,
            Event::Command(Command::AmendOrder {
                command: OWNER,
                id: "9".into(),
                price: Some(new_price),
                amount: None,
            }),
        );
        let actions = prepared_now(&mut e);
        let status = actions
            .iter()
            .find_map(|a| match a {
                Action::Http(r) if kind_of_read(r) => Some(r),
                _ => None,
            })
            .expect("one fresh partial sizing read");
        answer_order_status(&mut e, status);
        let actions = prepared_now(&mut e);
        let cancel = actions
            .into_iter()
            .find_map(|a| match a {
                Action::Http(r) if r.url.ends_with("/exchange") => Some(r),
                _ => None,
            })
            .expect("cancel after sizing");
        assert_eq!(body(&cancel)["action"]["type"], "cancel");
        let order = replacement(&mut e, &cancel);
        assert_eq!(body(&order)["action"]["builder"]["f"], 10, "{kind:?}");
        assert_eq!(body(&order)["action"]["orders"][0]["s"], "1", "{kind:?}");
    }
}
fn kind_of_read(r: &HttpRequest) -> bool {
    kind(r) == "orderStatus"
}

#[test]
fn sizing_response_at_the_exclusive_deadline_keeps_the_protection() {
    review_sizing_receipt_deadline(5000., false);
}

#[test]
fn a_cancel_prepared_before_the_deadline_cannot_claim_after_it() {
    use safe_cex_engine::request_context::{HttpAction, Prepared};
    for claim_at in [NOW + 5000., NOW + 5001.] {
        let (mut e, _, _) = boot(true);
        let issued = begin_amend(&mut e);
        let read = issued
            .iter()
            .find_map(|a| match a {
                Action::Http(r) if kind(r) == "orderStatus" => Some(r),
                _ => None,
            })
            .unwrap();
        answer_order_status(&mut e, read);
        let (preparation, request) = e
            .drain_actions()
            .find_map(|a| match a {
                Action::ManagedHttp(a) => match *a {
                    HttpAction::Prepare {
                        preparation,
                        request,
                        ..
                    } if request.url.ends_with("/exchange") => Some((preparation, request)),
                    _ => None,
                },
                _ => None,
            })
            .expect("cancel owns a genuine prepared route before deadline");
        e.http_prepared(
            NOW,
            preparation,
            Prepared {
                id: request.id.0,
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
            .expect("signed cancel bound before deadline");
        assert!(
            e.claim_http(claim_at, permit).is_err(),
            "expired cancel must never be released"
        );
        let actions = prepared_now(&mut e);
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
        );
        assert_eq!(e.store().order("9").unwrap().status, OrderStatus::Open);
        assert!(actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: OWNER, error }) if error.outcome == Some(Outcome::NotSent))));
    }
}

#[test]
fn a_cancel_released_in_time_still_replaces_after_the_pre_cancel_deadline() {
    let (mut e, cancel, _) = cancel_protection(true);
    e.handle(
        NOW + 5001.,
        Event::HttpResponse {
            request: cancel.id,
            response: safe_cex_engine::Response {
                status: 200,
                headers: "",
                body: CANCEL_ACK,
            },
        },
    );
    let actions = prepared_now(&mut e);
    assert!(actions.iter().any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange") && body(r)["action"]["type"] == "order")));
}

#[test]
fn review_3098_retired_sizing_reply_cannot_release_a_new_amend_for_same_order() {
    review_sizing_owner(false);
}
#[test]
fn review_3098_successors_own_sizing_reply_still_releases_cancel() {
    review_sizing_owner(true);
}
#[test]
fn retired_sizing_failures_cannot_abort_or_rearm_the_successor() {
    for status in [429, 500] {
        review_sizing_owner_response(false, status);
    }
}
fn review_sizing_owner(use_current: bool) {
    review_sizing_owner_response(use_current, 200);
}
fn review_sizing_owner_response(use_current: bool, status: u16) {
    let (mut e, socket, _) = boot(true);
    let actions = begin_amend(&mut e);
    let old = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if kind(r) == "orderStatus" => Some(r.clone()),
            _ => None,
        })
        .unwrap();
    let timer = actions
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == NOW + 5000. => Some(*timer),
            _ => None,
        })
        .unwrap();
    e.handle(NOW + 5000., Event::TimerFired { timer });
    let failed = prepared_now(&mut e);
    assert!(failed.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: OWNER, error }) if error.outcome == Some(Outcome::NotSent))));
    assert_eq!(e.store().order("9").unwrap().status, OrderStatus::Open);
    fresh_mark(&mut e, socket, NOW + 5100.);
    e.handle(
        NOW + 5100.,
        Event::Command(Command::AmendOrder {
            command: OWNER + 1,
            id: "9".into(),
            price: Some(70.),
            amount: None,
        }),
    );
    let actions = prepared_now(&mut e);
    let current = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if kind(r) == "orderStatus" => Some(r.clone()),
            _ => None,
        })
        .expect("new command owns a distinct fresh sizing read");
    assert_ne!(old.id, current.id);
    let before = serde_json::to_value(e.store().order("9").unwrap()).unwrap();
    e.handle(7150., Event::TimerFired { timer });
    let stale_timer = prepared_now(&mut e);
    assert!(!stale_timer.iter().any(|a| matches!(
        a,
        Action::Http(_) | Action::Notice(Notice::CommandFailed { .. })
    )));
    let response = if use_current { current.id } else { old.id };
    e.handle(NOW + 5200., Event::HttpResponse {
        request: response,
        response: safe_cex_engine::Response { status, headers: "",
            body: r#"{"status":"order","order":{"order":{"coin":"BTC","oid":9,"side":"A","limitPx":"120","triggerPx":"120","origSz":"0","sz":"0","reduceOnly":true,"orderType":"Take Profit Market","children":[],"isPositionTpsl":true},"status":"open"}}"#,
        },
    });
    let actions = prepared_now(&mut e);
    let canceled = actions
        .iter()
        .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")));
    assert_eq!(
        canceled, use_current,
        "a retired read must not borrow the successor command's deadline or authority"
    );
    if !use_current {
        assert_eq!(
            serde_json::to_value(e.store().order("9").unwrap()).unwrap(),
            before
        );
        assert!(!actions.iter().any(|a| matches!(
            a,
            Action::Notice(Notice::CommandFailed { .. })
                | Action::Notice(Notice::CommandDone { .. })
        )));
        e.handle(7300., Event::HttpResponse {request: current.id, response: safe_cex_engine::Response {status:200, headers:"", body:r#"{"status":"order","order":{"order":{"coin":"BTC","oid":9,"side":"A","limitPx":"120","triggerPx":"120","origSz":"0","sz":"0","reduceOnly":true,"orderType":"Take Profit Market","children":[],"isPositionTpsl":true},"status":"open"}}"#}});
        assert!(
            prepared_now(&mut e)
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
        );
    }
}

#[test]
fn a_retired_sizing_reply_after_timeout_alone_does_not_change_the_order() {
    let (mut e, _, _) = boot(true);
    let actions = begin_amend(&mut e);
    let old = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if kind(r) == "orderStatus" => Some(r),
            _ => None,
        })
        .unwrap();
    let timer = actions
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == NOW + 5000. => Some(*timer),
            _ => None,
        })
        .unwrap();
    e.handle(7000., Event::TimerFired { timer });
    prepared_now(&mut e);
    let before = serde_json::to_value(e.store().order("9").unwrap()).unwrap();
    e.handle(7200., Event::HttpResponse {request: old.id, response: safe_cex_engine::Response {status:200, headers:"", body:r#"{"status":"order","order":{"order":{"coin":"BTC","oid":9,"side":"A","limitPx":"80","origSz":"100","sz":"3"},"status":"open"}}"#}});
    let actions = prepared_now(&mut e);
    assert!(!actions.iter().any(|a| matches!(
        a,
        Action::Http(_)
            | Action::Notice(Notice::CommandFailed { .. })
            | Action::Notice(Notice::CommandDone { .. })
    )));
    assert_eq!(
        serde_json::to_value(e.store().order("9").unwrap()).unwrap(),
        before
    );
}

/// The amend pre-read's answer, and the failure it settles the amend with.
fn sizing_read_refusal(body: &str) -> safe_cex_engine::VenueError {
    let (mut e, _, _) = boot(true);
    let actions = begin_amend(&mut e);
    let read = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if kind(r) == "orderStatus" => Some(r.clone()),
            _ => None,
        })
        .expect("sizing read");
    reply(&mut e, &read, 200, body);
    let actions = prepared_now(&mut e);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange"))),
        "nothing is canceled or placed"
    );
    assert_eq!(e.store().order("9").unwrap().status, OrderStatus::Open);
    actions
        .into_iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed {
                command: OWNER,
                error,
            }) => Some(error),
            _ => None,
        })
        .expect("the amend settles")
}

// TEALSTREET-NEXT-EK9: `unknownOid` is Hyperliquid saying it does not know the order,
// a clear answer that was reported as an unreadable read.
#[test]
fn an_unknown_oid_sizing_read_says_hyperliquid_does_not_know_the_order() {
    let error = sizing_read_refusal(r#"{"status":"unknownOid"}"#);
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::Rejected));
    assert_eq!(
        error.message,
        "Hyperliquid amendment not sent: Hyperliquid does not know this order (it may have filled or been cancelled)"
    );
}

#[test]
fn a_malformed_sizing_read_is_still_unreadable() {
    let error = sizing_read_refusal(r#"{"status":"mystery"}"#);
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert_eq!(error.kind, None);
    assert_eq!(
        error.message,
        "Hyperliquid amendment not sent: the order read was unreadable"
    );
}

fn fresh_mark(e: &mut Engine<Hyperliquid>, socket: SocketId, now: f64) {
    use base64::Engine as _;
    let raw = br#"{"BTC":{"markPx":"100"}}"#;
    let zipped = miniz_oxide::deflate::compress_to_vec(raw, 6);
    let text = serde_json::json!({"channel":"fastAssetCtxs","data":base64::engine::general_purpose::STANDARD.encode(zipped)}).to_string();
    message(e, socket, now, &text);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn sizing_prerequisite_uses_write_reserve() {
    let (mut e, _, _) = boot(true);
    e.handle(
        NOW,
        Event::Command(Command::AmendOrder {
            command: OWNER,
            id: "9".into(),
            price: Some(75.),
            amount: None,
        }),
    );
    e.prepare_dispatch(NOW);
    let actions: Vec<_> = e.drain_actions().collect();
    let mut reads = 0;
    for action in actions {
        if let Action::ManagedHttp(action) = action
            && let safe_cex_engine::request_context::HttpAction::Prepare {
                preparation,
                request,
                ..
            } = *action
        {
            assert_eq!(kind(&request), "orderStatus");
            assert!(e.http_request_write_owned(preparation));
            reads += 1;
        }
    }
    assert_eq!(reads, 1);
}

/// TEAL-950 decision: a trader is never refused for reducing risk. Without a confirmed
/// approval, a stop or take profit moves with no approval read and no builder.
#[test]
fn an_unconfirmed_account_moves_its_protection_without_the_builder() {
    for approval in [None, Some("0")] {
        let (mut e, _, held) = boot(false);
        if let Some(answer) = approval {
            reply(&mut e, &held[0], 200, answer);
            e.drain_actions().for_each(drop);
        }
        let actions = begin_amend(&mut e);
        let reads: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                Action::Http(r) => Some(kind(r)),
                _ => None,
            })
            .collect();
        assert_eq!(reads, ["orderStatus"], "{approval:?}: no approval read");
        let sizing = actions
            .iter()
            .find_map(|a| match a {
                Action::Http(r) => Some(r.clone()),
                _ => None,
            })
            .unwrap();
        answer_order_status(&mut e, &sizing);
        let cancel = prepared_now(&mut e)
            .into_iter()
            .find_map(|a| match a {
                Action::Http(r) if r.url.ends_with("/exchange") => Some(r),
                _ => None,
            })
            .expect("cancel at once");
        let order = replacement(&mut e, &cancel);
        assert!(
            body(&order)["action"].get("builder").is_none(),
            "{approval:?}: {}",
            body(&order)
        );
        assert_eq!(body(&order)["action"]["orders"][0]["r"], true);
    }
}

/// TEAL-950 decision: placements that only reduce or protect carry the builder only with a
/// confirmed approval; one that opens a position always carries it.
#[test]
fn only_an_opening_placement_needs_the_approval() {
    for approved in [false, true] {
        let (mut e, _, _) = boot(approved);
        let orders: Vec<safe_cex_engine::model::PlaceOrderOpts> = serde_json::from_str(
            r#"[{"symbol":"BTC-PERP","type":"limit","side":"buy","price":90,"amount":1},
                {"symbol":"BTC-PERP","type":"limit","side":"sell","price":130,"amount":1,"reduceOnly":true}]"#,
        )
        .unwrap();
        e.handle(
            NOW,
            Event::Command(Command::PlaceOrders { command: 7, orders }),
        );
        let mut writes = Vec::new();
        let mut actions = prepared_now(&mut e);
        for step in 1..=4 {
            let sent: Vec<_> =
                advance_packet_timers(&mut e, actions, NOW + 1000. * f64::from(step))
                    .into_iter()
                    .filter_map(|a| match a {
                        Action::Http(r) if r.url.ends_with("/exchange") => Some(r),
                        _ => None,
                    })
                    .collect();
            for write in &sent {
                let rows = body(write)["action"]["orders"].as_array().unwrap().len();
                let statuses = vec![r#"{"resting":{"oid":12}}"#; rows].join(",");
                writes.push(body(write));
                reply(
                    &mut e,
                    write,
                    200,
                    &format!(
                        r#"{{"status":"ok","response":{{"type":"order","data":{{"statuses":[{statuses}]}}}}}}"#
                    ),
                );
            }
            actions = prepared_now(&mut e);
        }
        let builders: Vec<_> = writes
            .iter()
            .flat_map(|w| {
                let action = &w["action"];
                action["orders"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|o| (o["r"].as_bool().unwrap(), action.get("builder").is_some()))
                    .collect::<Vec<_>>()
            })
            .collect();
        assert!(
            builders.contains(&(false, true)),
            "{approved}: {builders:?}"
        );
        assert!(
            builders.contains(&(true, approved)),
            "{approved}: {builders:?}"
        );
    }
}

// TEAL-797: with many accounts the shared budget is held by reconciliation, and this
// account's three routine read slots are busy. The approval read the amend waits on must
// still go out at once as a critical read, or the amend refuses unsent at its bound and
// every order queued behind it waits that long.
#[test]
fn an_amend_s_approval_read_does_not_wait_behind_busy_routine_reads() {
    use safe_cex_engine::HttpReadClass;
    let (mut e, held) = boot_opening(false);
    assert_eq!(held.len(), 1, "the startup approval read is still out");
    e.handle(
        NOW,
        Event::Command(Command::Venue {
            command: 5,
            action: safe_cex_engine::VenueAction::RefreshSettings { symbol: None },
        }),
    );
    let refresh: Vec<String> = prepared_now(&mut e)
        .iter()
        .filter_map(|a| match a {
            Action::Http(r) => Some(kind(r)),
            _ => None,
        })
        .collect();
    assert!(
        refresh.contains(&"clearinghouseState".to_owned())
            && refresh.contains(&"frontendOpenOrders".to_owned())
            && !refresh.contains(&"maxBuilderFee".to_owned()),
        "every routine slot is busy and a settings check's approval read waits: {refresh:?}"
    );
    let (approval, _) = amend_parked_on_approval(&mut e);
    assert_eq!(e.http_read_class(approval.id), HttpReadClass::Critical);
    reply(&mut e, &approval, 200, "30");
    let cancel = prepared_now(&mut e)
        .into_iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => Some(r),
            _ => None,
        })
        .expect("cancel once approved");
    assert_eq!(body(&cancel)["action"]["type"], "cancel");
}
