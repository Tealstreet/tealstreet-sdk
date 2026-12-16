//! TEAL-804 (TEALSTREET-NEXT-EZQ): an amend whose order read misses its budget names
//! that read, so the host can tell admission from a dispatched read nobody answered.
mod support;

use safe_cex_engine::request_context::{Claim, HttpAction, Prepared};
use safe_cex_engine::write_plan::ElementResult;
use safe_cex_engine::{Action, Command, ErrorKind, Event, LogEvent, Notice, Outcome};
use support::*;

const NOW: f64 = 2000.;
const READ_BUDGET_MS: f64 = 5000.;
const STOP: &str = r#"{"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":9,"side":"A","limitPx":"80","triggerPx":"80","origSz":"1","sz":"1","reduceOnly":true,"orderType":"Stop Market"},"status":"open"}]}"#;

/// Where the host holds the order read when the amend's budget ends.
#[derive(Clone, Copy, Debug)]
enum Host {
    /// Still preparing: the shared `/info` admission has not let it out.
    Admission,
    /// Released to fetch and never answered.
    Sent,
}

struct Expired {
    sizing: safe_cex_engine::RequestId,
    actions: Vec<Action>,
}

fn expire(host: Host) -> Expired {
    let (mut e, socket) = ready("disabled");
    message(&mut e, socket, 1500., STOP);
    e.drain_actions().for_each(drop);
    e.handle_command(
        NOW,
        Command::AmendOrder {
            command: 7,
            id: "9".into(),
            price: Some(75.),
            amount: None,
        },
        Some(20_000),
    )
    .unwrap();
    let now = safe_cex_engine::test_support::dispatch_now(&e);
    e.prepare_dispatch(now);
    let mut sizing = None;
    let mut wait = None;
    let mut queue: std::collections::VecDeque<_> = e.drain_actions().collect();
    while let Some(action) = queue.pop_front() {
        match action {
            Action::SetTimer { timer, at_ms } if at_ms == NOW + READ_BUDGET_MS => {
                wait = Some(timer)
            }
            Action::ManagedHttp(action) => match *action {
                HttpAction::Prepare {
                    preparation,
                    request,
                    ..
                } if request
                    .body
                    .as_deref()
                    .is_some_and(|b| b.contains("orderStatus")) =>
                {
                    sizing = Some(request.id);
                    if matches!(host, Host::Sent) {
                        e.http_prepared(
                            now,
                            preparation,
                            Prepared {
                                id: request.id.0,
                                expires_at: None,
                            },
                        );
                    }
                }
                HttpAction::Bind { permit, .. } => {
                    assert!(matches!(e.claim_http(now, permit), Ok(Claim::Released(_))));
                }
                _ => {}
            },
            _ => {}
        }
        queue.extend(e.drain_actions());
    }
    let sizing = sizing.expect("the amend reads its order first");
    let wait = wait.expect("the read budget is armed");
    e.handle(NOW + READ_BUDGET_MS, Event::TimerFired { timer: wait });
    Expired {
        sizing,
        actions: e.drain_actions().collect(),
    }
}

fn read_failure(actions: &[Action]) -> Option<&LogEvent> {
    actions.iter().find_map(|a| match a {
        Action::Notice(Notice::Event(event))
            if event.code == "request.failed"
                && event.fields.contains(&("readKind", "amendSource".into())) =>
        {
            Some(event)
        }
        _ => None,
    })
}

#[test]
fn an_expired_order_read_names_its_request_and_releases_it() {
    for host in [Host::Admission, Host::Sent] {
        let Expired { sizing, actions } = expire(host);
        let error = actions
            .iter()
            .find_map(|a| match a {
                Action::Notice(Notice::CommandFailed { command: 7, error }) => Some(error),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{host:?}: the amend ends at its read budget"));
        assert_eq!(
            error.message,
            "Hyperliquid amendment not sent: the order read did not answer"
        );
        assert_eq!(error.outcome, Some(Outcome::NotSent));
        assert_eq!(error.kind, Some(ErrorKind::Timeout));
        // Nothing was cancelled or placed, yet the plan still reports its unsent rows:
        // `workerErrorProtectionTags` must not read them as a partial effect.
        assert!(error.protection.is_none());
        let elements = &error
            .elements
            .as_ref()
            .expect("the plan rows are recorded")
            .0;
        assert!(!elements.is_empty());
        assert!(
            elements
                .iter()
                .all(|element| matches!(element.result, ElementResult::NotSent { .. }))
        );
        // The host joins this ID to its admission stage before the cancel below runs.
        let event = read_failure(&actions)
            .unwrap_or_else(|| panic!("{host:?}: the expired read is reported: {actions:?}"));
        assert!(
            event
                .fields
                .contains(&("httpTimeoutRequest", sizing.0.to_string().into())),
            "{host:?}: {event:?}"
        );
        assert!(event.fields.contains(&("kind", "timeout".into())));
        let event_at = actions
            .iter()
            .position(|a| matches!(a, Action::Notice(Notice::Event(e)) if std::ptr::eq(e, event)))
            .unwrap();
        let cancel_at = actions
            .iter()
            .position(|a| {
                matches!(a, Action::ManagedHttp(action)
                if matches!(action.as_ref(), HttpAction::Cancel { preparation, .. }
                    if preparation.attempt().request == sizing))
            })
            .unwrap_or_else(|| panic!("{host:?}: the orphaned read is released: {actions:?}"));
        assert!(
            event_at < cancel_at,
            "{host:?}: diagnosis precedes the cancel"
        );
    }
}

#[test]
fn a_late_answer_after_expiry_sends_nothing() {
    let (mut e, socket) = ready("disabled");
    message(&mut e, socket, 1500., STOP);
    e.drain_actions().for_each(drop);
    e.handle_command(
        NOW,
        Command::AmendOrder {
            command: 7,
            id: "9".into(),
            price: Some(75.),
            amount: None,
        },
        Some(20_000),
    )
    .unwrap();
    let actions = prepared_now(&mut e);
    let sizing = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if kind(r) == "orderStatus" => Some(r.clone()),
            _ => None,
        })
        .unwrap();
    let actions = advance_packet_timers(&mut e, actions, NOW + READ_BUDGET_MS);
    assert!(actions.iter().any(|a| matches!(a,
        Action::Notice(Notice::CommandFailed { command: 7, error })
            if error.outcome == Some(Outcome::NotSent))));
    answer_order_status(&mut e, &sizing);
    let actions = prepared_now(&mut e);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange"))),
        "{actions:?}"
    );
}
