mod spot_support;
use safe_cex_engine::{Action, ErrorKind, Event, Notice, TimerId};
use safe_cex_venue_kraken::{KrakenSpot, Options};
use std::collections::HashMap;

const REFUSAL: &str = "HTTP transport request failed (cause: unsupported-venue-route)";

fn advance(
    engine: &mut safe_cex_engine::Engine<KrakenSpot>,
    now: &mut f64,
    timers: &mut HashMap<TimerId, f64>,
    actions: Vec<Action>,
) -> Vec<Action> {
    let mut observed = Vec::new();
    let mut pending = actions;
    for _ in 0..10_000 {
        for action in pending {
            match &action {
                Action::SetTimer { timer, at_ms } => {
                    timers.insert(*timer, *at_ms);
                }
                Action::ClearTimer { timer } => {
                    timers.remove(timer);
                }
                _ => {}
            }
            observed.push(action);
        }
        let Some((&timer, &at)) = timers.iter().min_by(|a, b| a.1.total_cmp(b.1)) else {
            return observed;
        };
        if at > 120_000. {
            return observed;
        }
        timers.remove(&timer);
        *now = at.max(*now);
        engine.handle(*now, Event::TimerFired { timer });
        pending = safe_cex_engine::test_support::prepared_actions(engine, *now);
    }
    panic!("timer fixture did not advance through the observation window");
}

#[test]
fn spot_asset_pairs_refusal_is_one_terminal_notice_without_timer_retries() {
    let mut engine = safe_cex_engine::test_support::seeded_engine(KrakenSpot::new(Options {
        public_data_only: true,
        ..Options::default()
    }));
    engine.start(0.);
    let initial = safe_cex_engine::test_support::prepared_actions(&mut engine, 0.);
    let request = initial
        .iter()
        .find_map(|a| match a {
            Action::Http(r) => Some(r),
            _ => None,
        })
        .unwrap();
    assert!(request.url.ends_with("AssetPairs"));
    engine.handle(
        1.,
        Event::HttpFailed {
            request: request.id,
            error: REFUSAL,
        },
    );
    let actions = safe_cex_engine::test_support::prepared_actions(&mut engine, 1.);
    let mut timers = HashMap::new();
    for action in initial {
        if let Action::SetTimer { timer, at_ms } = action {
            timers.insert(timer, at_ms);
        }
    }
    let actions = advance(&mut engine, &mut 1., &mut timers, actions);
    assert!(
        !actions.iter().any(|a| matches!(a, Action::Http(_))),
        "{actions:?}"
    );
    let terminal: Vec<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::StartupFailed { error, .. }) => Some(error),
            _ => None,
        })
        .collect();
    assert_eq!(terminal.len(), 1, "{actions:?}");
    assert_eq!(terminal[0].kind, Some(ErrorKind::Unsupported));
    assert!(
        terminal[0]
            .message
            .contains("this venue route is unsupported by the Tealstreet relay")
    );
    assert!(!actions.iter().any(|a| matches!(a, Action::Notice(Notice::Event(event)) if event.message.contains("retry scheduled"))));
    engine.handle(120_001., Event::NetworkRestored);
    engine.handle(
        120_002.,
        Event::Command(safe_cex_engine::Command::Venue {
            command: 10,
            action: safe_cex_engine::VenueAction::RefreshMarkets,
        }),
    );
    assert!(
        !safe_cex_engine::test_support::prepared_actions(&mut engine, 120_002.)
            .iter()
            .any(|a| matches!(a, Action::Http(_)))
    );
    engine.handle(120_003., Event::ReconnectRoutes);
    let resumed = safe_cex_engine::test_support::prepared_actions(&mut engine, 120_003.);
    assert_eq!(
        resumed
            .iter()
            .filter(|a| matches!(a, Action::Http(r) if r.url.ends_with("AssetPairs")))
            .count(),
        1
    );
    engine.handle(120_004., Event::ReconnectRoutes);
    assert!(
        !safe_cex_engine::test_support::prepared_actions(&mut engine, 120_004.)
            .iter()
            .any(|a| matches!(a, Action::Http(_)))
    );
    let mut replacement = safe_cex_engine::test_support::seeded_engine(KrakenSpot::new(Options {
        public_data_only: true,
        ..Options::default()
    }));
    replacement.start(120_003.);
    assert!(
        safe_cex_engine::test_support::prepared_actions(&mut replacement, 120_003.)
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("AssetPairs")))
    );
}

#[test]
fn private_read_refusal_stops_transport_retries_and_periodic_polls() {
    let mut engine =
        safe_cex_engine::test_support::seeded_engine(KrakenSpot::new(spot_support::options()));
    engine.start(0.);
    let mut timers = HashMap::new();
    let mut refused = false;
    let mut terminal = 0;
    for _ in 0..15 {
        let actions = safe_cex_engine::test_support::prepared_actions(&mut engine, 0.);
        if actions.is_empty() {
            break;
        }
        for action in actions {
            match action {
                Action::SetTimer { timer, at_ms } => {
                    timers.insert(timer, at_ms);
                }
                Action::ClearTimer { timer } => {
                    timers.remove(&timer);
                }
                Action::Http(request) if request.url.contains("/public/") => {
                    let body = if request.url.ends_with("AssetPairs") {
                        spot_support::META
                    } else {
                        spot_support::TICKERS
                    };
                    spot_support::reply_at(&mut engine, 0., &request, body);
                }
                Action::Http(request) => {
                    refused = true;
                    engine.handle(
                        0.,
                        Event::HttpFailed {
                            request: request.id,
                            error: REFUSAL,
                        },
                    );
                }
                Action::Notice(Notice::StartupFailed { error, .. }) => {
                    assert_eq!(error.kind, Some(ErrorKind::Unsupported));
                    terminal += 1;
                }
                _ => {}
            }
        }
    }
    assert!(refused);
    let actions = advance(&mut engine, &mut 0., &mut timers, Vec::new());
    assert!(
        !actions.iter().any(|a| matches!(a, Action::Http(_))),
        "{actions:?}"
    );
    terminal += actions
        .iter()
        .filter(|a| matches!(a, Action::Notice(Notice::StartupFailed { .. })))
        .count();
    assert_eq!(terminal, 1, "{actions:?}");
    engine.handle(120_001., Event::ReconnectRoutes);
    let resumed = safe_cex_engine::test_support::prepared_actions(&mut engine, 120_001.);
    assert!(
        resumed
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("Balance")))
    );
    assert!(
        resumed
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("OpenOrders")))
    );
    let poll = resumed
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == 130_001. => Some(*timer),
            _ => None,
        })
        .expect("private polling resumes");
    for action in &resumed {
        if let Action::Http(request) = action {
            let body = if request.url.ends_with("Balance") {
                spot_support::BALANCE
            } else {
                spot_support::OPEN
            };
            spot_support::reply_at(&mut engine, 120_001., request, body);
        }
    }
    engine.drain_actions().for_each(drop);
    engine.handle(130_001., Event::TimerFired { timer: poll });
    assert!(
        safe_cex_engine::test_support::prepared_actions(&mut engine, 130_001.)
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("Balance")))
    );
}

#[test]
fn transient_timeout_still_retries_discovery() {
    let mut engine = safe_cex_engine::test_support::seeded_engine(KrakenSpot::new(Options {
        public_data_only: true,
        ..Options::default()
    }));
    engine.start(0.);
    let initial = safe_cex_engine::test_support::prepared_actions(&mut engine, 0.);
    let request = initial
        .iter()
        .find_map(|a| match a {
            Action::Http(r) => Some(r),
            _ => None,
        })
        .unwrap();
    engine.handle(
        1.,
        Event::HttpFailed {
            request: request.id,
            error: "HTTP transport request failed (cause: timeout)",
        },
    );
    let actions = safe_cex_engine::test_support::prepared_actions(&mut engine, 1.);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::StartupFailed { .. })))
    );
    let actions = advance(&mut engine, &mut 1., &mut HashMap::new(), actions);
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("AssetPairs"))),
        "{actions:?}"
    );
}

#[test]
fn refusal_after_private_startup_reports_once_without_rejecting_credentials() {
    let (mut engine, _, _) = spot_support::ready(false);
    let order = serde_json::from_str(
        r#"{"symbol":"XBT/USD","type":"limit","side":"buy","amount":1,"price":99}"#,
    )
    .unwrap();
    engine.handle(
        spot_support::NOW,
        Event::Command(safe_cex_engine::Command::PlaceOrders {
            command: 99,
            orders: vec![order],
        }),
    );
    let write = spot_support::requests(&mut engine).pop().unwrap();
    engine.handle(
        spot_support::NOW,
        Event::HttpFailed {
            request: write.id,
            error: "transient timeout",
        },
    );
    let requests = spot_support::requests(&mut engine);
    let request = requests
        .iter()
        .find(|r| r.url.ends_with("OpenOrders"))
        .unwrap();
    engine.handle(
        spot_support::NOW,
        Event::HttpFailed {
            request: request.id,
            error: REFUSAL,
        },
    );
    let actions = safe_cex_engine::test_support::prepared_actions(&mut engine, spot_support::NOW);
    let errors: Vec<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::Event(event))
                if event.level == safe_cex_engine::Level::Error =>
            {
                Some(event)
            }
            _ => None,
        })
        .collect();
    assert_eq!(errors.len(), 1, "{actions:?}");
    assert!(
        errors[0]
            .message
            .contains("this venue route is unsupported by the Tealstreet relay")
    );
    assert!(
        errors[0]
            .fields
            .contains(&("causeCode", "UNSUPPORTED_VENUE_ROUTE".into()))
    );
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::Deactivate)))
    );
    engine.handle(spot_support::NOW + 1., Event::NetworkRestored);
    engine.handle(
        spot_support::NOW + 2.,
        Event::Command(safe_cex_engine::Command::Venue {
            command: 11,
            action: safe_cex_engine::VenueAction::RefreshOrders { symbols: None },
        }),
    );
    assert!(spot_support::requests(&mut engine).is_empty());
}

#[test]
fn refused_write_keeps_unknown_outcome_and_reconciliation_without_resending() {
    let (mut engine, _, _) = spot_support::ready(false);
    let order = serde_json::from_str(
        r#"{"symbol":"XBT/USD","type":"limit","side":"buy","amount":1,"price":99}"#,
    )
    .unwrap();
    engine.handle(
        spot_support::NOW,
        Event::Command(safe_cex_engine::Command::PlaceOrders {
            command: 100,
            orders: vec![order],
        }),
    );
    let request = spot_support::requests(&mut engine).pop().unwrap();
    assert!(request.url.ends_with("AddOrder"));
    engine.handle(
        spot_support::NOW,
        Event::HttpFailed {
            request: request.id,
            error: REFUSAL,
        },
    );
    let actions = safe_cex_engine::test_support::prepared_actions(&mut engine, spot_support::NOW);
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 100, error }) if error.outcome == Some(safe_cex_engine::Outcome::Unknown))));
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("AddOrder")))
    );
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("OpenOrders"))),
        "{actions:?}"
    );
}
