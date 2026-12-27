mod spot_support;
use safe_cex_engine::{Action, ErrorKind, Event, Notice, TimerId};
use safe_cex_venue_kraken::{KrakenSpot, Options};
use spot_support::Plain;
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
    engine.set_account_startup(true);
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
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("BalanceEx")))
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
            let body = if request.url.ends_with("BalanceEx") {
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
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("BalanceEx")))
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

#[test]
fn stale_private_deliveries_cannot_rehold_or_overwrite_reconnected_reads() {
    for late_success in [false, true] {
        let mut e =
            safe_cex_engine::test_support::seeded_engine(KrakenSpot::new(spot_support::options()));
        e.set_account_startup(true);
        e.start(0.);
        let initial = safe_cex_engine::test_support::prepared_actions(&mut e, 0.);
        let market = initial
            .into_iter()
            .find_map(|a| {
                if let Action::Http(r) = a {
                    Some(r)
                } else {
                    None
                }
            })
            .unwrap();
        spot_support::reply_at(&mut e, 0., &market, spot_support::META);
        let startup = safe_cex_engine::test_support::prepared_actions(&mut e, 0.);
        let reads: Vec<_> = startup
            .into_iter()
            .filter_map(|a| {
                if let Action::Http(r) = a {
                    Some(r)
                } else {
                    None
                }
            })
            .collect();
        let balance = reads.iter().find(|r| r.url.ends_with("BalanceEx")).unwrap();
        let stale_orders = reads
            .iter()
            .find(|r| r.url.ends_with("OpenOrders"))
            .unwrap();
        let ticker = reads.iter().find(|r| r.url.ends_with("Ticker")).unwrap();
        spot_support::reply_at(&mut e, 0., ticker, spot_support::TICKERS);
        e.handle(
            1.,
            Event::HttpFailed {
                request: balance.id,
                error: REFUSAL,
            },
        );
        safe_cex_engine::test_support::prepared_actions(&mut e, 1.);
        e.handle(2., Event::ReconnectRoutes);
        let resumed = safe_cex_engine::test_support::prepared_actions(&mut e, 2.);
        let resumed_reads: Vec<_> = resumed
            .iter()
            .filter_map(|a| {
                if let Action::Http(r) = a {
                    Some(r)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(resumed_reads.len(), 2);
        let poll = resumed
            .iter()
            .find_map(|a| {
                if let Action::SetTimer { timer, at_ms } = a {
                    (*at_ms == 10002.).then_some(*timer)
                } else {
                    None
                }
            })
            .unwrap();
        for read in resumed_reads {
            spot_support::reply_at(
                &mut e,
                4.,
                read,
                if read.url.ends_with("BalanceEx") {
                    spot_support::BALANCE
                } else {
                    spot_support::OPEN
                },
            );
        }
        safe_cex_engine::test_support::prepared_actions(&mut e, 4.);
        if late_success {
            spot_support::reply_at(
                &mut e,
                5.,
                stale_orders,
                &spot_support::OPEN.replace("O-100", "O-stale"),
            );
            assert!(e.store().order("O-100").is_some());
            assert!(e.store().order("O-stale").is_none());
        } else {
            e.handle(
                5.,
                Event::HttpFailed {
                    request: stale_orders.id,
                    error: REFUSAL,
                },
            );
        }
        let stale = safe_cex_engine::test_support::prepared_actions(&mut e, 5.);
        let cancelled_new_poll = stale
            .iter()
            .any(|a| matches!(a, Action::ClearTimer { timer } if *timer == poll));
        let another_terminal = stale
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::StartupFailed { .. })));
        e.handle(10002., Event::TimerFired { timer: poll });
        let final_actions = safe_cex_engine::test_support::prepared_actions(&mut e, 10002.);
        let private_reads = final_actions
            .iter()
            .filter(|a| matches!(a, Action::Http(_)))
            .count();
        assert!(!another_terminal, "{stale:?}");
        assert!(!cancelled_new_poll, "{stale:?}");
        assert_eq!(private_reads, 2, "{final_actions:?}");
    }
}

#[test]
fn stale_public_refusal_cannot_rehold_reconnected_discovery() {
    let (mut engine, _, _) = spot_support::ready(true);
    let now = spot_support::NOW;
    for command in [90, 91] {
        engine.handle(
            now,
            Event::Command(safe_cex_engine::Command::FetchCandles {
                command,
                symbol: "XBT/USD".into(),
                interval: safe_cex_engine::model::Interval::M1,
                from_ms: None,
                to_ms: None,
                limit: None,
            }),
        );
    }
    let requests = spot_support::requests(&mut engine);
    assert_eq!(requests.len(), 2);
    engine.handle(
        now,
        Event::HttpFailed {
            request: requests[0].id,
            error: REFUSAL,
        },
    );
    let held = safe_cex_engine::test_support::prepared_actions(&mut engine, now);
    assert_eq!(held.iter().filter(|a| matches!(a, Action::Notice(Notice::Event(event)) if event.fields.contains(&("causeCode", "UNSUPPORTED_VENUE_ROUTE".into())))).count(), 1);
    engine.handle(now, Event::ReconnectRoutes);
    let resumed = spot_support::requests(&mut engine);
    assert_eq!(resumed.len(), 1);
    assert!(resumed[0].url.ends_with("AssetPairs"));
    engine.handle(
        now,
        Event::HttpFailed {
            request: requests[1].id,
            error: REFUSAL,
        },
    );
    let stale = safe_cex_engine::test_support::prepared_actions(&mut engine, now);
    assert!(!stale.iter().any(|a| matches!(a, Action::Notice(Notice::Event(event)) if event.fields.contains(&("causeCode", "UNSUPPORTED_VENUE_ROUTE".into())))));
    spot_support::reply_at(&mut engine, now, &resumed[0], spot_support::META);
    spot_support::requests(&mut engine);
    engine.handle(
        now,
        Event::Command(safe_cex_engine::Command::FetchCandles {
            command: 92,
            symbol: "XBT/USD".into(),
            interval: safe_cex_engine::model::Interval::M1,
            from_ms: None,
            to_ms: None,
            limit: None,
        }),
    );
    assert_eq!(spot_support::requests(&mut engine).len(), 1);
}

#[test]
fn retired_socket_token_refusal_does_not_hold_replacement_reads() {
    let (mut engine, _, private) = spot_support::ready_without_private_open();
    let now = spot_support::NOW;
    let old = private.unwrap();
    engine.handle(now, Event::WsOpened { socket: old });
    let old_request = spot_support::requests(&mut engine).pop().unwrap();
    assert!(old_request.url.ends_with("GetWebSocketsToken"));
    engine.handle(
        now,
        Event::WsClosed {
            socket: old,
            code: 1006,
        },
    );
    let timer = engine
        .drain_plain()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if (now + 750. ..=now + 1000.).contains(&at_ms) => {
                Some(timer)
            }
            _ => None,
        })
        .unwrap();
    engine.handle(now + 1000., Event::TimerFired { timer });
    let new = engine
        .drain_plain()
        .find_map(|a| match a {
            Action::WsConnect { socket, .. } => Some(socket),
            _ => None,
        })
        .unwrap();
    engine.handle(now + 1000., Event::WsOpened { socket: new });
    let current = spot_support::requests(&mut engine).pop().unwrap();
    engine.handle(
        now + 1001.,
        Event::HttpFailed {
            request: old_request.id,
            error: REFUSAL,
        },
    );
    let stale: Vec<_> = engine.drain_actions().collect();
    assert!(
        !stale.iter().any(|a| matches!(
            a,
            Action::Notice(Notice::StartupFailed { .. }) | Action::Notice(Notice::Event(_))
        )),
        "{stale:?}"
    );
    engine.handle(
        now + 1002.,
        Event::HttpFailed {
            request: current.id,
            error: REFUSAL,
        },
    );
    let held: Vec<_> = engine.drain_actions().collect();
    assert!(held.iter().any(|a| matches!(a, Action::Notice(Notice::Event(event)) if event.fields.contains(&("causeCode", "UNSUPPORTED_VENUE_ROUTE".into())))), "{held:?}");
    assert!(held.iter().any(|a| matches!(a, Action::ClearTimer { .. })));
}

#[test]
fn reconnect_resumes_refused_ticker_reseed_after_same_catalogue() {
    let http_at = |engine: &mut safe_cex_engine::Engine<KrakenSpot>, now| {
        safe_cex_engine::test_support::prepared_actions(engine, now)
            .into_iter()
            .filter_map(|a| match a {
                Action::Http(r) => Some(r),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let mut engine = safe_cex_engine::test_support::seeded_engine(KrakenSpot::new(Options {
        public_data_only: true,
        ..Options::default()
    }));
    engine.start(0.);
    let markets = http_at(&mut engine, 0.).pop().unwrap();
    let mut partial: serde_json::Value = serde_json::from_str(spot_support::META).unwrap();
    partial["result"]
        .as_object_mut()
        .unwrap()
        .remove("XETHZUSD");
    partial["result"]["broken"] = serde_json::json!({ "pair_decimals": "bad" });
    spot_support::reply_at(&mut engine, 0., &markets, &partial.to_string());
    let actions = safe_cex_engine::test_support::prepared_actions(&mut engine, 0.);
    let retry = actions
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms <= 1000. => Some(*timer),
            _ => None,
        })
        .unwrap();
    let ticker = actions
        .into_iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.ends_with("Ticker") => Some(r),
            _ => None,
        })
        .unwrap();
    spot_support::reply_at(&mut engine, 0., &ticker, spot_support::TICKERS);
    safe_cex_engine::test_support::prepared_actions(&mut engine, 0.);
    engine.handle(1000., Event::TimerFired { timer: retry });
    let refresh = http_at(&mut engine, 1000.).pop().unwrap();
    spot_support::reply_at(&mut engine, 1000., &refresh, spot_support::META);
    let reseed = http_at(&mut engine, 1000.).pop().unwrap();
    assert!(reseed.url.ends_with("Ticker"));
    engine.handle(
        1001.,
        Event::HttpFailed {
            request: reseed.id,
            error: REFUSAL,
        },
    );
    safe_cex_engine::test_support::prepared_actions(&mut engine, 1001.);
    engine.handle(1002., Event::ReconnectRoutes);
    let resumed = http_at(&mut engine, 1002.).pop().unwrap();
    assert!(resumed.url.ends_with("AssetPairs"));
    spot_support::reply_at(&mut engine, 1003., &resumed, spot_support::META);
    let resumed = http_at(&mut engine, 1003.);
    assert!(
        resumed.iter().any(|r| r.url.ends_with("Ticker")),
        "{resumed:?}"
    );
}
