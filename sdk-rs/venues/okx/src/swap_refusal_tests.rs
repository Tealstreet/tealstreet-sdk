//! The engine refuses a linked pair's next call after OKX accepted the old stop's cancel.
use super::Okx;
use super::freshness_test_support::*;
use safe_cex_engine::error::Protection;
use safe_cex_engine::request_context::Error;
use safe_cex_engine::{Action, Command, Engine, Event, Method, Notice, Outcome, VenueError};
use std::cell::RefCell;
use std::collections::VecDeque;

thread_local! { static REFUSALS: RefCell<VecDeque<Error>> = const { RefCell::new(VecDeque::new()) }; }

/// Read by `next_slot` in place of the engine's own refusal.
pub(crate) fn next_refusal() -> Option<Error> {
    REFUSALS.with_borrow_mut(VecDeque::pop_front)
}

const SPOT: &str = r#"{"instId":"BTC-USDT","instType":"SPOT","baseCcy":"BTC","quoteCcy":"USDT","state":"live","lotSz":"0.00001","tickSz":"0.1","minSz":"0.0001","maxLmtSz":"100","maxMktSz":"1000000"}"#;
const LAST: &str = r#"{"instId":"BTC-USDT","last":"40000","open24h":"38000","bidPx":"39999.9","askPx":"40000.1","vol24h":"1.25","volCcy24h":"50000"}"#;
const STOP: &str = r#"{"instId":"BTC-USDT","instType":"SPOT","tdMode":"cash","algoId":"777","algoClOrdId":"spotStop","ordType":"conditional","state":"live","side":"sell","sz":"0.001","slTriggerPx":"35000","slOrdPx":"-1","slTriggerPxType":"last"}"#;
const ACCEPTED: &str = r#"{"algoId":"777","sCode":"0","sMsg":""}"#;

fn spot_with_a_stop() -> Engine<Okx> {
    let mut engine = engine_with_constructor(
        FixtureOptions {
            key: Some("test-key".into()),
            secret: Some("test-secret".into()),
            passphrase: Some("test-passphrase".into()),
            ..FixtureOptions::default()
        },
        Okx::new_spot,
    )
    .unwrap();
    engine.start(0.0);
    let mut pending = prepared(&mut engine, 0.0);
    while let Some(action) = pending.pop() {
        let Action::Http(http) = &action else {
            continue;
        };
        let has = |path: &str| http.url.contains(path);
        let row = if has("public/instruments") {
            SPOT
        } else if has("market/tickers") {
            LAST
        } else if has("account/config") {
            r#"{"posMode":"net_mode","acctLv":"2"}"#
        } else if has("account/balance") {
            r#"{"totalEq":"100","details":[{"ccy":"BTC","cashBal":"0.002","availBal":"0.002","eq":"0.002","eqUsd":"80"}]}"#
        } else if has("ordType=oco") || has("ordType=conditional") {
            STOP
        } else {
            ""
        };
        reply(&mut engine, &action, &envelope(row), 2.0);
        pending.extend(prepared(&mut engine, 2.0));
    }
    assert!(engine.store().order("777_sl").is_some());
    engine
}

/// The one write among these actions, by path, with its body.
fn write(actions: &[Action], path: &str) -> (Action, serde_json::Value) {
    let writes: Vec<_> = actions
        .iter()
        .filter_map(|action| match action {
            Action::Http(r) if r.method != Method::Get => Some((action, r)),
            _ => None,
        })
        .collect();
    let [(action, request)] = writes.as_slice() else {
        panic!("expected one write: {actions:?}")
    };
    assert!(request.url.ends_with(path), "{}", request.url);
    let body = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    ((*action).clone(), body)
}

fn failed(actions: &[Action]) -> VenueError {
    actions
        .iter()
        .find_map(|action| match action {
            Action::Notice(Notice::CommandFailed { error, .. }) => Some(error.clone()),
            _ => None,
        })
        .expect("the command fails")
}

/// Links the stop, then lets the engine refuse the calls after its accepted cancel.
fn refused_after_the_cancel(reasons: &[Error]) -> (Engine<Okx>, Vec<Action>) {
    let mut engine = spot_with_a_stop();
    let pair = serde_json::json!({
        "type":"conditional","side":"sell","symbol":"BTCUSDT","amount":0.001,"reduceOnly":true,
        "stopLoss":35000,"takeProfit":45000,"replacesOrderId":"777_sl"
    });
    engine.handle(
        3.0,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![serde_json::from_value(pair).unwrap()],
        }),
    );
    let (cancel, _) = write(&prepared(&mut engine, 3.0), "/trade/cancel-algos");
    REFUSALS.with_borrow_mut(|queue| queue.extend(reasons));
    reply(&mut engine, &cancel, &envelope(ACCEPTED), 4.0);
    assert!(next_refusal().is_none(), "every refusal was used");
    let after = prepared(&mut engine, 4.0);
    (engine, after)
}

const REASONS: [Error; 4] = [Error::Stale, Error::Revoked, Error::TimedOut, Error::State];

#[test]
fn a_refused_pair_call_puts_the_old_stop_back() {
    for reason in REASONS {
        let (mut engine, after) = refused_after_the_cancel(&[reason]);
        let (back, body) = write(&after, "/trade/order-algo");
        assert_eq!(body["algoClOrdId"], "spotStop");
        assert_eq!(body["ordType"], "conditional");
        assert_eq!(body["slTriggerPx"], "35000");
        assert!(body.get("tpTriggerPx").is_none(), "{body}");
        reply(&mut engine, &back, &envelope(ACCEPTED), 5.0);
        let error = failed(&prepared(&mut engine, 5.0));
        assert_eq!(
            error.message,
            format!("{reason}; your original order was put back")
        );
        assert_eq!(error.protection, Some(Protection::Restored));
    }
}

/// A plan that is really over refuses the put-back too.
#[test]
fn a_put_back_the_engine_refuses_too_says_the_stop_is_gone() {
    for reason in REASONS {
        let (engine, after) = refused_after_the_cancel(&[reason, reason]);
        assert!(
            !after
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.method != Method::Get)),
            "{after:?}"
        );
        let error = failed(&after);
        assert_eq!(
            error.message,
            format!(
                "{reason}; restoring the original order couldn’t be prepared: {reason}; protection is not in place; re-place it now"
            )
        );
        assert_eq!(error.protection, Some(Protection::Unprotected));
        assert_ne!(error.outcome, Some(Outcome::Unknown));
        assert_ne!(
            engine.store().order("777_sl").map(|order| order.status),
            Some(safe_cex_engine::model::OrderStatus::Open)
        );
    }
}
