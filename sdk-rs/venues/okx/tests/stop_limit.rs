//! TEAL-1178: a stop whose trigger and limit price differ rests as an OKX stop-limit with
//! both prices. It used to go out as a market stop triggering at the limit price.
#![allow(dead_code)]
mod support;

use safe_cex_engine::{Action, Command, Engine, Event, Method, Notice, Outcome};
use safe_cex_venue_okx::Okx;
use serde_json::{Value, json};
use support::*;

fn stop(kind: &str, side: &str, trigger: f64, limit: f64) -> Value {
    json!({"symbol":"BTCUSDT","type":kind,"side":side,"amount":0.1,"price":limit,"triggerPrice":trigger,"reduceOnly":true,"timeInForce":"GoodTillCancel"})
}

fn place(e: &mut Engine<Okx>, order: &Value) -> Vec<Action> {
    let orders = vec![serde_json::from_str(&order.to_string()).unwrap()];
    e.handle(
        5.,
        Event::Command(Command::PlaceOrders { command: 1, orders }),
    );
    prepared(e, 5.)
}

fn sent(out: &[Action]) -> Vec<Value> {
    out.iter()
        .filter_map(|a| match a {
            Action::Http(r) if r.method != Method::Get => {
                assert!(r.url.ends_with("/api/v5/trade/order-algo"), "{}", r.url);
                Some(serde_json::from_str(r.body.as_deref().unwrap()).unwrap())
            }
            _ => None,
        })
        .collect()
}

#[test]
fn a_limit_stop_keeps_both_prices_on_its_own_hedge_leg() {
    for hedged in [false, true] {
        for (kind, side, leg, trigger, limit) in [
            ("stop_market", "sell", "sl", 39000., 38900.),
            ("stop_market", "sell", "sl", 39000., 39100.),
            ("stop_market", "buy", "sl", 41000., 41100.),
            ("take_profit_market", "sell", "tp", 41000., 40900.),
            ("take_profit_market", "buy", "tp", 39000., 39100.),
        ] {
            let mut e = trading_engine();
            e.store_mut().set_hedged(hedged);
            let out = place(&mut e, &stop(kind, side, trigger, limit));
            let bodies = sent(&out);
            let [b] = bodies.as_slice() else {
                panic!("one algo: {out:?}")
            };
            assert_eq!(b["ordType"], "conditional");
            assert_eq!(b["side"], side);
            assert_eq!(b[format!("{leg}TriggerPx")], trigger.to_string());
            assert_eq!(b[format!("{leg}OrdPx")], limit.to_string());
            assert_eq!(b["reduceOnly"], true);
            assert!(b["sz"].is_string());
            assert!(b.get("closeFraction").is_none());
            let closes = if side == "sell" { "long" } else { "short" };
            assert_eq!(b.get("posSide"), hedged.then(|| json!(closes)).as_ref());
        }
    }
}

#[test]
fn a_stop_with_one_price_still_runs_at_market() {
    for order in [
        stop("stop_market", "sell", 39000., 39000.),
        json!({"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0.1,"price":39000}),
        json!({"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0.1,"triggerPrice":39000}),
    ] {
        let mut e = trading_engine();
        let b = sent(&place(&mut e, &order)).remove(0);
        assert_eq!(b["slTriggerPx"], "39000", "{order}");
        assert_eq!(b["slOrdPx"], "-1", "{order}");
    }
}

/// OKX 51330: closeFraction is only available for stop market orders.
#[test]
fn a_limit_stop_okx_cannot_hold_is_refused_unsent() {
    let mut whole = stop("stop_market", "sell", 39000., 38900.);
    whole["amount"] = json!(0);
    let mut post_only = stop("stop_market", "sell", 39000., 38900.);
    post_only["timeInForce"] = json!("PostOnly");
    for (order, says) in [(whole, "needs a size"), (post_only, "good till cancelled")] {
        let mut e = trading_engine();
        let out = place(&mut e, &order);
        assert!(sent(&out).is_empty());
        let error = out
            .iter()
            .find_map(|a| match a {
                Action::Notice(Notice::CommandFailed { command: 1, error }) => Some(error),
                _ => None,
            })
            .expect("refusal");
        assert!(error.message.contains(says), "{}", error.message);
        assert_eq!(error.outcome, Some(Outcome::NotSent));
    }
}

/// TEAL-1194: a limit order with a trigger went straight to the book as a plain limit.
#[test]
fn an_entry_with_a_trigger_waits_for_it() {
    for (kind, order_px) in [("limit", "39000"), ("market", "-1")] {
        for hedged in [false, true] {
            let mut e = trading_engine();
            e.store_mut().set_hedged(hedged);
            let order = json!({"symbol":"BTCUSDT","type":kind,"side":"buy","amount":0.1,"price":39000,"triggerPrice":41000});
            let bodies = sent(&place(&mut e, &order));
            let [b] = bodies.as_slice() else {
                panic!("one trigger order for {kind}")
            };
            assert_eq!(b["ordType"], "trigger");
            assert_eq!(b["triggerPx"], "41000");
            assert_eq!(b["orderPx"], order_px);
            assert_eq!(b.get("posSide"), hedged.then(|| json!("long")).as_ref());
        }
    }
}

/// TEAL-1232: the flag was dropped, so the trigger could open a position. In hedge mode OKX
/// holds it on the leg it closes (live 2026-12-26: read back `reduceOnly: true`, and fired
/// after the position closed it ended 51169 with nothing opened).
#[test]
fn a_reduce_only_trigger_closes_its_hedge_leg() {
    for (kind, order_px) in [
        ("conditional", "39000"),
        ("limit", "39000"),
        ("market", "-1"),
    ] {
        for (side, closes, opens) in [("sell", "long", "short"), ("buy", "short", "long")] {
            for reduce in [true, false] {
                let mut e = trading_engine();
                e.store_mut().set_hedged(true);
                let order = json!({"symbol":"BTCUSDT","type":kind,"side":side,"amount":0.1,"price":39000,"triggerPrice":41000,"reduceOnly":reduce});
                let bodies = sent(&place(&mut e, &order));
                let [b] = bodies.as_slice() else {
                    panic!("one trigger order for {kind}")
                };
                assert_eq!(b["ordType"], "trigger");
                assert_eq!(b["orderPx"], order_px);
                assert_eq!(b["posSide"], if reduce { closes } else { opens });
                assert_eq!(b.get("reduceOnly"), reduce.then_some(json!(true)).as_ref());
            }
        }
    }
    let mut e = trading_engine();
    e.store_mut().set_hedged(true);
    let close = json!({"symbol":"BTCUSDT","type":"conditional","side":"sell","amount":0.1,"triggerPrice":41000,"close":true});
    let bodies = sent(&place(&mut e, &close));
    assert_eq!(bodies[0]["posSide"], "long");
    assert_eq!(bodies[0]["reduceOnly"], true);
}

/// One refused row stops the whole command, so its siblings never go out alone.
#[test]
fn a_refused_reduce_only_trigger_sends_none_of_its_batch() {
    let mut e = trading_engine();
    let orders = [
        json!({"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.1,"price":39000}),
        json!({"symbol":"BTCUSDT","type":"conditional","side":"sell","amount":0.1,"triggerPrice":38000,"reduceOnly":true}),
    ];
    let orders = orders
        .iter()
        .map(|order| serde_json::from_str(&order.to_string()).unwrap())
        .collect();
    e.handle(
        5.,
        Event::Command(Command::PlaceOrders { command: 1, orders }),
    );
    let out = prepared(&mut e, 5.);
    assert!(
        !out.iter()
            .any(|a| matches!(a, Action::Http(r) if r.method != Method::Get))
    );
    assert!(out.iter().any(|a| matches!(a,
        Action::Notice(Notice::CommandFailed { command: 1, error })
        if error.message.contains("reduce-only") && error.outcome == Some(Outcome::NotSent))));
}

/// One-way mode takes neither flag (`reduceOnly` answers 51205), so the order would open or rest
/// differently than asked.
#[test]
fn an_entry_with_a_trigger_okx_cannot_hold_is_refused_unsent() {
    for (kind, field, value, says) in [
        ("limit", "reduceOnly", json!(true), "reduce-only"),
        ("conditional", "reduceOnly", json!(true), "reduce-only"),
        ("conditional", "close", json!(true), "reduce-only"),
        (
            "limit",
            "timeInForce",
            json!("PostOnly"),
            "good till cancelled",
        ),
        ("limit", "stopLoss", json!(38000), "stop entry"),
    ] {
        let mut order = json!({"symbol":"BTCUSDT","type":kind,"side":"buy","amount":0.1,"price":39000,"triggerPrice":41000});
        order[field] = value;
        let mut e = trading_engine();
        let out = place(&mut e, &order);
        assert!(sent(&out).is_empty(), "{field}");
        assert!(
            out.iter().any(|a| matches!(a,
                Action::Notice(Notice::CommandFailed { command: 1, error })
                if error.message.contains(says) && error.outcome == Some(Outcome::NotSent))),
            "{field}: {out:?}"
        );
    }
}

/// TEAL-1370: a close goes out reduce-only, and in hedge mode on the leg it closes.
#[test]
fn a_close_order_reduces_the_held_side_in_both_position_modes() {
    for hedged in [false, true] {
        for kind in ["limit", "market"] {
            for (side, held) in [("sell", "long"), ("buy", "short")] {
                let mut e = trading_engine();
                e.store_mut().set_hedged(hedged);
                let out = place(
                    &mut e,
                    &json!({"symbol":"BTCUSDT","type":kind,"side":side,"amount":0.1,"price":40000,"close":true}),
                );
                let body = out
                    .iter()
                    .find_map(|a| match a {
                        Action::Http(r) if r.method != Method::Get => r.body.clone(),
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("one order: {out:?}"));
                let sent: Value = serde_json::from_str(&body).unwrap();
                let sent = sent.get(0).unwrap_or(&sent);
                assert_eq!(sent["reduceOnly"], true, "{body}");
                assert_eq!(
                    sent.get("posSide"),
                    hedged.then(|| json!(held)).as_ref(),
                    "{body}"
                );
            }
        }
    }
}
