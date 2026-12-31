//! Bulk chart/history work must leave room for a genuine amend prerequisite.
mod support;
use safe_cex_engine::model::Interval;
use safe_cex_engine::test_support::prepared_now;
use safe_cex_engine::{Action, Command, Event, Query};
use support::*;

// AGT-113: candle reservations follow the sent span, so `limit: Some(5000)` at this
// suite's 2 s clock no longer reserves the maximum. These saturating reads now ask
// an explicit span of more than 6,000 one-minute candles (120 each) instead.
const MAXIMAL_SPAN_MS: f64 = 400_000_000.;

#[test]
fn native_bulk_candles_are_bounded_before_the_shared_host_budget() {
    let (mut e, _) = ready("disabled");
    for command in 100..110 {
        e.handle(
            2000.,
            Event::Command(Command::FetchCandles {
                command,
                symbol: "BTC-PERP".into(),
                interval: Interval::M1,
                limit: None,
                from_ms: Some(0.),
                to_ms: Some(MAXIMAL_SPAN_MS),
            }),
        );
    }
    let actions = prepared_now(&mut e);
    let count = actions
        .iter()
        .filter(|a| matches!(a, Action::Http(r) if kind(r) == "candleSnapshot"))
        .count();
    assert!(
        count > 0 && count <= 7,
        "native bulk must leave a critical reserve, got {count}"
    );
}

fn candle_requests(actions: &[Action]) -> Vec<serde_json::Value> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Http(r) if kind(r) == "candleSnapshot" => {
                Some(serde_json::from_str(r.body.as_deref().unwrap()).unwrap())
            }
            _ => None,
        })
        .collect()
}

// AGT-113 (Sentry E6Z): every candle read reserved the 5,000-candle maximum (104), so a
// chart's 330-bar first reads took ~15 s each behind each other at a 0.1-0.3 s venue.
#[test]
fn chart_sized_candle_reads_reserve_their_span_not_the_venue_maximum() {
    let (mut e, _) = ready("disabled");
    // Ten 330-bar reads are 260 weight; at 104 each only seven fitted the 800 ceiling.
    let to = 1_800_000_000_000.;
    for command in 100..110 {
        e.handle(
            2000.,
            Event::Command(Command::FetchCandles {
                command,
                symbol: "BTC-PERP".into(),
                interval: Interval::M1,
                limit: None,
                from_ms: Some(to - 330. * 60_000.),
                to_ms: Some(to),
            }),
        );
    }
    let sent = candle_requests(&prepared_now(&mut e));
    assert_eq!(sent.len(), 10, "every chart-sized read dispatches at once");
    let req = &sent[0]["req"];
    let span = req["endTime"].as_u64().unwrap() - req["startTime"].as_u64().unwrap();
    assert_eq!(
        span,
        330 * 60_000,
        "the reservation is derived from the sent span"
    );
}

#[test]
fn native_caller_history_cannot_take_the_critical_reserve() {
    let (mut e, _) = ready("disabled");
    for command in 100..110 {
        e.handle(
            2000.,
            Event::Command(Command::Query {
                command,
                query: Query::Fills {
                    symbol: None,
                    order_id: None,
                    from_ms: Some(1.),
                    to_ms: Some(2000.),
                    limit: None,
                },
            }),
        );
    }
    let actions = prepared_now(&mut e);
    let count = actions
        .iter()
        .filter(|a| matches!(a, Action::Http(r) if kind(r) == "userFillsByTime"))
        .count();
    assert!(
        count > 0 && count <= 6,
        "caller history is bulk, not critical: {count}"
    );
}

#[test]
fn a_genuine_amend_sizing_read_uses_the_reserve_after_bulk_saturates() {
    use safe_cex_engine::HttpReadClass;
    let (mut e, socket) = ready("disabled");
    message(
        &mut e,
        socket,
        1500.,
        r#"{"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":9,"side":"A","limitPx":"80","triggerPx":"80","origSz":"0","sz":"0","reduceOnly":true,"orderType":"Stop Market"},"status":"open"}]}"#,
    );
    e.drain_actions().for_each(drop);
    for command in 100..110 {
        e.handle(
            2000.,
            Event::Command(Command::FetchCandles {
                command,
                symbol: "BTC-PERP".into(),
                interval: Interval::M1,
                limit: None,
                from_ms: Some(0.),
                to_ms: Some(MAXIMAL_SPAN_MS),
            }),
        );
    }
    let actions = prepared_now(&mut e);
    let bulk: Vec<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Http(r) if kind(r) == "candleSnapshot" => Some(r),
            _ => None,
        })
        .collect();
    assert!(!bulk.is_empty());
    for read in bulk {
        assert_eq!(e.http_read_class(read.id), HttpReadClass::Bulk);
    }
    e.handle(
        2001.,
        Event::Command(Command::AmendOrder {
            command: 90,
            id: "9".into(),
            price: Some(75.),
            amount: None,
        }),
    );
    let actions = prepared_now(&mut e);
    let sizing = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if kind(r) == "orderStatus" => Some(r),
            _ => None,
        })
        .expect("bulk must leave genuine amend sizing immediately admissible");
    assert_eq!(e.http_read_class(sizing.id), HttpReadClass::Critical);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange"))),
        "sizing still precedes cancel"
    );
    answer_order_status(&mut e, sizing);
    let actions = prepared_now(&mut e);
    let cancel = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => Some(r),
            _ => None,
        })
        .expect("only its own fresh sizing releases cancel");
    assert_eq!(
        e.http_read_class(cancel.id),
        HttpReadClass::Normal,
        "exchange writes bypass info admission"
    );
}

// TEAL-797: the client-ID lookup settles a placement whose answer was lost. Queued as bulk
// it could not be admitted while many accounts' reconciliation held the shared budget, so
// it failed "HTTP admission deadline expired" beside an order that had filled.
#[test]
fn a_client_order_id_lookup_is_critical_and_goes_out_after_bulk_saturates() {
    let (mut e, _) = ready("disabled");
    for command in 100..110 {
        e.handle(
            2000.,
            Event::Command(Command::FetchCandles {
                command,
                symbol: "BTC-PERP".into(),
                interval: Interval::M1,
                limit: None,
                from_ms: Some(0.),
                to_ms: Some(MAXIMAL_SPAN_MS),
            }),
        );
    }
    prepared_now(&mut e);
    e.handle(
        2000.,
        Event::Command(Command::Query {
            command: 120,
            query: Query::OrderByClientId {
                symbol: "BTC-PERP".into(),
                client_order_id: "0x00000000000000000000000000000001".into(),
            },
        }),
    );
    let actions = prepared_now(&mut e);
    let read = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if kind(r) == "orderStatus" => Some(r),
            _ => None,
        })
        .expect("the lookup is not held behind bulk reads");
    assert_eq!(
        e.http_read_class(read.id),
        safe_cex_engine::HttpReadClass::Critical
    );
    assert_eq!(
        e.http_read_class(safe_cex_engine::RequestId(u64::MAX)),
        safe_cex_engine::HttpReadClass::Normal
    );
}

#[test]
fn queued_candles_expire_at_their_original_caller_deadline_without_a_late_send() {
    let (mut e, _) = ready("disabled");
    for command in 100..110 {
        e.handle(
            2000.,
            Event::Command(Command::FetchCandles {
                command,
                symbol: "BTC-PERP".into(),
                interval: Interval::M1,
                limit: None,
                from_ms: Some(0.),
                to_ms: Some(MAXIMAL_SPAN_MS),
            }),
        );
    }
    let actions = prepared_now(&mut e);
    let sent: std::collections::HashSet<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Http(r) if kind(r) == "candleSnapshot" => Some(r.id),
            _ => None,
        })
        .collect();
    assert!(sent.len() < 10);
    let timers: Vec<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms <= 22000. => Some(*timer),
            _ => None,
        })
        .collect();
    assert!(!timers.is_empty());
    let mut actions = Vec::new();
    for timer in timers {
        e.handle(22000., Event::TimerFired { timer });
        actions.extend(prepared_now(&mut e));
    }
    assert!(!actions.iter().any(
        |a| matches!(a, Action::Http(r) if kind(r) == "candleSnapshot" && !sent.contains(&r.id))
    ));
    let failures: Vec<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Notice(safe_cex_engine::Notice::CommandFailed { command, error })
                if *command >= 100 + sent.len() as u32 && *command < 110 =>
            {
                Some((*command, error))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        failures.len(),
        10 - sent.len(),
        "every queued caller receives a visible timeout"
    );
    assert!(
        failures
            .iter()
            .all(|(_, error)| error.kind == Some(safe_cex_engine::ErrorKind::Timeout))
    );
}

#[test]
fn bulk_refills_continuously_instead_of_waiting_for_a_minute_reset() {
    let (mut e, _) = ready("disabled");
    for command in 100..108 {
        e.handle(
            2000.,
            Event::Command(Command::FetchCandles {
                command,
                symbol: "BTC-PERP".into(),
                interval: Interval::M1,
                limit: None,
                from_ms: Some(0.),
                to_ms: Some(MAXIMAL_SPAN_MS),
            }),
        );
    }
    let mut now = 2000.;
    let mut completed = 0;
    for _ in 0..20 {
        let actions = prepared_now(&mut e);
        for action in &actions {
            if let Action::Http(read) = action
                && kind(read) == "candleSnapshot"
            {
                reply(&mut e, read, 200, "[]");
                completed += 1;
            }
            assert!(
                !matches!(action, Action::Notice(safe_cex_engine::Notice::CommandFailed {command, ..}) if (100..108).contains(command))
            );
        }
        if completed == 8 {
            break;
        }
        let (timer, at) = actions
            .iter()
            .filter_map(|a| match a {
                Action::SetTimer { timer, at_ms } if *at_ms > now && *at_ms < 22000. => {
                    Some((*timer, *at_ms))
                }
                _ => None,
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .expect("queued bulk owns a refill wake inside its original bound");
        now = at;
        e.handle(now, Event::TimerFired { timer });
    }
    assert_eq!(completed, 8);
    assert!(now < 22000.);
}
