mod spot_support;

use safe_cex_engine::{Action, Command, ErrorKind, Event, Notice, Outcome, Response, VenueAction};
use spot_support::*;

fn refused_read(path: &str, status: u16, native: &str) -> Vec<Action> {
    refused_read_codes(path, status, &[native], 1)
}

fn refused_read_codes(path: &str, status: u16, codes: &[&str], sends: usize) -> Vec<Action> {
    let mut engine = safe_cex_engine::test_support::seeded_engine(
        safe_cex_venue_kraken::KrakenSpot::new(options()),
    );
    engine.start(NOW);
    let mut seen = 0;
    'poll: for _ in 0..12 {
        let actions = safe_cex_engine::test_support::prepared_actions(&mut engine, NOW);
        for action in actions {
            match action {
                Action::Http(request) if request.url.ends_with(path) => {
                    seen += 1;
                    let body = serde_json::json!({"error": codes}).to_string();
                    engine.handle(
                        NOW,
                        Event::HttpResponse {
                            request: request.id,
                            response: Response {
                                status,
                                headers: "",
                                body: &body,
                            },
                        },
                    );
                    if seen == sends {
                        return engine.drain_plain().collect();
                    }
                    continue 'poll;
                }
                Action::Http(request) => {
                    let body = if request.url.ends_with("AssetPairs") {
                        META
                    } else if request.url.ends_with("Ticker") {
                        TICKERS
                    } else if request.url.ends_with("BalanceEx") {
                        BALANCE
                    } else if request.url.ends_with("OpenOrders") {
                        OPEN
                    } else if request.url.ends_with("GetWebSocketsToken") {
                        r#"{"error":[],"result":{"token":"test-token","expires":900}}"#
                    } else {
                        panic!("unexpected startup request");
                    };
                    reply(&mut engine, &request, body);
                }
                Action::WsConnect { socket, .. } => {
                    engine.handle(NOW, Event::WsOpened { socket });
                }
                _ => {}
            }
        }
    }
    panic!("missing startup read {path}");
}

fn error_events(actions: &[Action], kind: &str, native: &str) {
    for code in ["auth.rejected", "request.failed"] {
        let event = actions
            .iter()
            .find_map(|action| match action {
                Action::Notice(Notice::Event(event)) if event.code == code => Some(event),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing {code}"));
        assert!(event.message.contains(native), "{}", event.message);
        assert!(
            event
                .fields
                .iter()
                .any(|(name, value)| *name == "kind" && value.as_str() == Some(kind)),
            "{code} must retain {kind}"
        );
    }
    assert!(
        actions
            .iter()
            .any(|action| matches!(action, Action::Notice(Notice::Deactivate)))
    );
}

#[test]
fn permission_refusals_preserve_the_kind_and_closed_read_guidance() {
    for (path, permission) in [
        ("/0/private/BalanceEx", "Funds permissions - Query"),
        (
            "/0/private/OpenOrders",
            "Orders and trades - Query open orders & trades",
        ),
        ("/0/private/GetWebSocketsToken", "WebSocket interface - On"),
    ] {
        for status in [200, 400, 401, 403] {
            let actions = refused_read(path, status, "EGeneral:Permission denied");
            error_events(&actions, "authPermission", "EGeneral:Permission denied");
            for action in &actions {
                if let Action::Notice(Notice::Event(event)) = action
                    && matches!(event.code, "auth.rejected" | "request.failed")
                {
                    assert!(event.message.contains(path), "{}", event.message);
                    assert!(event.message.contains(permission), "{}", event.message);
                    if status == 200 {
                        assert!(event.fields.iter().any(|(name, value)| *name == "venueCode"
                            && value.as_str() == Some("EGeneral:Permission denied")));
                    }
                }
            }
            if path.ends_with("BalanceEx") {
                assert!(actions.iter().any(|action| matches!(
                    action,
                    Action::Notice(Notice::StartupFailed { error, .. })
                        if error.kind == Some(ErrorKind::AuthPermission)
                            && error.message.contains(path)
                            && error.message.contains(permission)
                )));
            }
        }
    }
}

#[test]
fn invalid_keys_remain_distinct_from_missing_read_permissions() {
    for status in [200, 400, 401, 403] {
        let actions = refused_read("/0/private/BalanceEx", status, "EAPI:Invalid key");
        error_events(&actions, "authInvalid", "EAPI:Invalid key");
        assert!(actions.iter().any(|action| matches!(
            action,
            Action::Notice(Notice::StartupFailed { error, .. })
                if error.kind == Some(ErrorKind::AuthInvalid)
        )));
        assert!(actions.iter().all(|action| !matches!(
            action,
            Action::Notice(Notice::Event(event))
                if event.message.contains("requires Kraken API permission")
        )));
    }
}

#[test]
fn nonce_refusals_do_not_become_permission_guidance_or_terminal_credential_refusals() {
    for path in [
        "/0/private/BalanceEx",
        "/0/private/OpenOrders",
        "/0/private/GetWebSocketsToken",
    ] {
        for status in [200, 400, 401, 403] {
            let actions = refused_read(path, status, "EAPI:Invalid nonce");
            let event = actions
                .iter()
                .find_map(|action| match action {
                    Action::Notice(Notice::Event(event)) if event.code == "request.failed" => {
                        Some(event)
                    }
                    _ => None,
                })
                .expect("nonce refusal retains its read failure");
            assert!(event.message.contains("EAPI:Invalid nonce"));
            assert!(!event.message.contains("requires Kraken API permission"));
            assert!(
                event
                    .fields
                    .iter()
                    .any(|(name, value)| *name == "kind" && value.as_str() == Some("authInvalid")),
                "HTTP {status}"
            );
            assert!(!actions.iter().any(|action| matches!(
                action,
                Action::Notice(Notice::Deactivate | Notice::StartupFailed { .. })
            )));
            assert!(!actions.iter().any(|action| matches!(
                action,
                Action::Notice(Notice::Event(event)) if event.code == "auth.rejected"
            )));
            assert!(!actions.iter().any(|action| matches!(
                action,
                Action::Http(request) if request.url.ends_with(path)
            )));
        }
    }
}

#[test]
fn exhausted_signatures_take_precedence_over_permission_in_either_code_order() {
    for codes in [
        vec!["EAPI:Invalid signature"],
        vec!["EAPI:Invalid signature", "EGeneral:Permission denied"],
        vec!["EGeneral:Permission denied", "EAPI:Invalid signature"],
    ] {
        for status in [200, 400, 401, 403] {
            let actions = refused_read_codes("/0/private/BalanceEx", status, &codes, 2);
            error_events(&actions, "authInvalid", "EAPI:Invalid signature");
            assert!(actions.iter().any(|action| matches!(
                action,
                Action::Notice(Notice::StartupFailed { error, .. })
                    if error.kind == Some(ErrorKind::AuthInvalid)
            )));
            assert!(actions.iter().all(|action| !matches!(
                action,
                Action::Notice(Notice::Event(event))
                    if event.message.contains("requires Kraken API permission")
            )));
        }
    }
}

#[test]
fn pre_startup_cancel_keeps_terminal_auth_diagnostics_and_its_write_classification() {
    for (status, command_kind, outcome) in [
        (400, Some(ErrorKind::Rejected), Outcome::Rejected),
        (403, Some(ErrorKind::AuthPermission), Outcome::Rejected),
        (200, Some(ErrorKind::AuthInvalid), Outcome::Rejected),
        (401, Some(ErrorKind::AuthInvalid), Outcome::Rejected),
        (408, None, Outcome::Unknown),
        (429, Some(ErrorKind::RateLimited), Outcome::Unknown),
        (500, None, Outcome::Unknown),
        (503, None, Outcome::Unknown),
    ] {
        let mut engine = safe_cex_engine::test_support::seeded_engine(
            safe_cex_venue_kraken::KrakenSpot::new(options()),
        );
        engine.start(NOW);
        engine.handle(
            NOW,
            Event::Command(Command::Venue {
                command: 74,
                action: VenueAction::CancelAccountOrders,
            }),
        );
        let sent = requests(&mut engine)
            .into_iter()
            .find(|request| request.url.ends_with("/0/private/CancelAll"))
            .expect("cancellation is admitted before account reads complete");
        engine.handle(
            NOW,
            Event::HttpResponse {
                request: sent.id,
                response: Response {
                    status,
                    headers: "",
                    body: r#"{"error":["EAPI:Invalid key"]}"#,
                },
            },
        );
        let actions = safe_cex_engine::test_support::prepared_actions(&mut engine, NOW);
        let failed = actions
            .iter()
            .find_map(|action| match action {
                Action::Notice(Notice::CommandFailed { command: 74, error }) => Some(error),
                _ => None,
            })
            .expect("cancellation fails with its original classified outcome");
        assert_eq!(failed.kind, command_kind, "HTTP {status}");
        assert_eq!(failed.outcome, Some(outcome), "HTTP {status}");
        let terminal = outcome == Outcome::Rejected;
        assert_eq!(
            actions.iter().any(|action| matches!(
                action,
                Action::Notice(Notice::StartupFailed { error, .. })
                    if error.kind == Some(ErrorKind::AuthInvalid)
            )),
            terminal,
            "HTTP {status} must preserve terminal startup classification"
        );
        assert_eq!(
            actions.iter().any(|action| matches!(
                action,
                Action::Notice(Notice::Event(event))
                    if event.code == "auth.rejected"
                        && event.fields.iter().any(|(name, value)|
                            *name == "kind" && value.as_str() == Some("authInvalid"))
            )),
            terminal,
            "HTTP {status} must preserve terminal auth classification"
        );
        assert_eq!(
            actions
                .iter()
                .any(|action| matches!(action, Action::Notice(Notice::Deactivate))),
            terminal
        );
        assert!(!actions.iter().any(|action| matches!(
            action, Action::Http(request) if request.url.ends_with("/0/private/CancelAll")
        )));
    }
}
