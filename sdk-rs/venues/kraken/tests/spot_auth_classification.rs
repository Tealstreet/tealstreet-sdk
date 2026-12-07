mod spot_support;

use safe_cex_engine::{Action, ErrorKind, Event, Notice, Response};
use spot_support::*;

fn refused_read(path: &str, status: u16, native: &str) -> Vec<Action> {
    let mut engine = safe_cex_engine::test_support::seeded_engine(
        safe_cex_venue_kraken::KrakenSpot::new(options()),
    );
    engine.start(NOW);
    for _ in 0..12 {
        let actions = safe_cex_engine::test_support::prepared_actions(&mut engine, NOW);
        for action in actions {
            match action {
                Action::Http(request) if request.url.ends_with(path) => {
                    let body = format!(r#"{{"error":["{native}"]}}"#);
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
                    return engine.drain_plain().collect();
                }
                Action::Http(request) => {
                    let body = if request.url.ends_with("AssetPairs") {
                        META
                    } else if request.url.ends_with("Ticker") {
                        TICKERS
                    } else if request.url.ends_with("Balance") {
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
        ("/0/private/Balance", "Funds permissions - Query"),
        (
            "/0/private/OpenOrders",
            "Orders and trades - Query open orders & trades",
        ),
        ("/0/private/GetWebSocketsToken", "WebSocket interface - On"),
    ] {
        for status in [200, 403] {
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
            if path.ends_with("Balance") {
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
    let actions = refused_read("/0/private/Balance", 200, "EAPI:Invalid key");
    error_events(&actions, "authInvalid", "EAPI:Invalid key");
    assert!(actions.iter().any(|action| matches!(
        action,
        Action::Notice(Notice::StartupFailed { error, .. })
            if error.kind == Some(ErrorKind::AuthInvalid)
    )));
}
