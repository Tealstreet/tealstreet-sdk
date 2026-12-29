//! The engine refuses a linked pair's next call after OKX accepted the old stop's cancel.
use super::Okx;
use super::freshness_test_support::*;
use safe_cex_engine::error::Protection;
use safe_cex_engine::request_context::Error;
use safe_cex_engine::{Action, Command, Engine, Event, Method, Notice, Outcome, VenueError};

const SPOT: &str = r#"{"instId":"BTC-USDT","instType":"SPOT","baseCcy":"BTC","quoteCcy":"USDT","state":"live","lotSz":"0.00001","tickSz":"0.1","minSz":"0.0001","maxLmtSz":"100","maxMktSz":"1000000"}"#;
const LAST: &str = r#"{"instId":"BTC-USDT","last":"40000","open24h":"38000","bidPx":"39999.9","askPx":"40000.1","vol24h":"1.25","volCcy24h":"50000"}"#;
const STOP: &str = r#"{"instId":"BTC-USDT","instType":"SPOT","tdMode":"cash","algoId":"777","algoClOrdId":"spotStop","ordType":"conditional","state":"live","side":"sell","sz":"0.001","slTriggerPx":"35000","slOrdPx":"-1","slTriggerPxType":"last"}"#;
const ACCEPTED: &str = r#"{"algoId":"777","sCode":"0","sMsg":""}"#;

fn spot_with_a_stop() -> Engine<Okx> {
    let mut engine = engine_with_constructor(trading_options(), Okx::new_spot).unwrap();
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

/// The one write among these actions, by path, with its body as sent.
fn write(actions: &[Action], path: &str) -> (Action, String) {
    let mut writes = actions.iter().filter_map(|action| match action {
        Action::Http(r) if r.method != Method::Get => Some((action, r)),
        _ => None,
    });
    let (action, sent) = writes.next().expect("a write");
    assert!(writes.next().is_none(), "one write: {actions:?}");
    assert!(sent.url.ends_with(path), "{}", sent.url);
    (action.clone(), sent.body.clone().unwrap())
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
fn refused_after_the_cancel(calls: &[Error], legs: &[Error]) -> (Engine<Okx>, Vec<Action>) {
    let mut engine = spot_with_a_stop();
    let pair = r#"{"type":"conditional","side":"sell","symbol":"BTCUSDT","amount":0.001,"reduceOnly":true,"stopLoss":35000,"takeProfit":45000,"replacesOrderId":"777_sl"}"#;
    engine.handle(
        3.0,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![serde_json::from_str(pair).unwrap()],
        }),
    );
    let (cancel, _) = write(&prepared(&mut engine, 3.0), "/trade/cancel-algos");
    let trading = &engine.venue().trading;
    trading.refused_calls.borrow_mut().extend(calls);
    trading.refused_legs.borrow_mut().extend(legs);
    reply(&mut engine, &cancel, &envelope(ACCEPTED), 4.0);
    let trading = &engine.venue().trading;
    assert!(trading.refused_calls.borrow().is_empty());
    assert!(trading.refused_legs.borrow().is_empty());
    let after = prepared(&mut engine, 4.0);
    (engine, after)
}

const REASONS: [Error; 4] = [Error::Stale, Error::Revoked, Error::TimedOut, Error::State];

#[test]
fn a_refused_pair_call_puts_the_old_stop_back() {
    for reason in REASONS {
        for (calls, legs) in [(&[reason][..], &[][..]), (&[], &[reason])] {
            let (mut engine, after) = refused_after_the_cancel(calls, legs);
            let (back, body) = write(&after, "/trade/order-algo");
            for part in [
                r#""algoClOrdId":"spotStop""#,
                r#""ordType":"conditional""#,
                r#""slTriggerPx":"35000""#,
            ] {
                assert!(body.contains(part), "{part} in {body}");
            }
            assert!(!body.contains("tpTriggerPx"), "{body}");
            reply(&mut engine, &back, &envelope(ACCEPTED), 5.0);
            let error = failed(&prepared(&mut engine, 5.0));
            assert_eq!(
                error.message,
                format!("{reason}; your original order was put back")
            );
            assert_eq!(error.protection, Some(Protection::Restored));
        }
    }
}

/// A plan that is really over refuses the put-back too, and both reasons are kept.
#[test]
fn a_put_back_the_engine_refuses_too_says_the_stop_is_gone() {
    let cases = REASONS.iter().zip(REASONS.iter().rev());
    for (first, second, by_leg) in cases.flat_map(|(a, b)| [(*a, *b, false), (*a, *b, true)]) {
        let both = [first, second];
        let (calls, legs): (&[Error], &[Error]) = if by_leg { (&[], &both) } else { (&both, &[]) };
        let (engine, after) = refused_after_the_cancel(calls, legs);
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
                "{first}; {second}; Your BTCUSDT stop was cancelled, but the linked pair was not sent and the stop could not be put back. These coins have no protection; please re-place it."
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
