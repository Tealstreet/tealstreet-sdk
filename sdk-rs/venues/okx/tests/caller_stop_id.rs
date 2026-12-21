//! TEAL-550: a caller's client order ID on one standalone stop-loss or take-profit goes
//! out verbatim as its `algoClOrdId`, so Auto SL can recognise its own stops. Live
//! 2026-12-13 (DOGE-USDT-SWAP, net mode): a sized and a `closeFraction` 1 conditional
//! both acked with the caller's `algoClOrdId`, and `orders-algo-pending`, `order-algo`
//! and the `orders-algo` channel all returned it.
#![allow(dead_code)]
mod support;

use safe_cex_engine::model::*;
use safe_cex_engine::{Action, Command, Engine, Event, Method, Notice, Outcome};
use safe_cex_venue_okx::Okx;
use support::*;

const CALLER: &str = "tsaslATHU6Cdlf7sufaXzbvLI60k1Vj8";

fn place(e: &mut Engine<Okx>, orders: &[&str]) -> Vec<Action> {
    let orders = orders
        .iter()
        .map(|text| serde_json::from_str(text).unwrap())
        .collect();
    e.handle(
        5.,
        Event::Command(Command::PlaceOrders { command: 1, orders }),
    );
    prepared(e, 5.)
}

fn writes(out: &[Action]) -> Vec<&Action> {
    out.iter()
        .filter(|a| matches!(a, Action::Http(r) if r.method != Method::Get))
        .collect()
}

fn body(a: &Action) -> serde_json::Value {
    let Action::Http(r) = a else {
        panic!("not HTTP")
    };
    serde_json::from_str(r.body.as_deref().unwrap()).unwrap()
}

fn refusal(out: &[Action]) -> &safe_cex_engine::VenueError {
    out.iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 1, error }) => Some(error),
            _ => None,
        })
        .unwrap_or_else(|| panic!("refusal reaches the caller: {out:?}"))
}

fn held_full_stop(client_order_id: Option<&str>) -> Order {
    Order {
        id: "77_sl".into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind: OrderType::StopLoss,
        side: OrderSide::Sell,
        price: 36000.,
        amount: 0.,
        filled: 0.,
        remaining: 0.,
        reduce_only: true,
        close: None,
        client_order_id: client_order_id.map(Into::into),
        time_in_force: Some(TimeInForce::GoodTillCancel),
        last_update: 4.,
        trigger_type: Some(StopTriggerType::MarkPrice),
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}

#[test]
fn a_sized_stop_sends_the_caller_id_as_its_algo_client_id() {
    let mut e = trading_engine();
    let out = place(
        &mut e,
        &[&format!(
            r#"{{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0.1,"price":36000,"triggerPrice":36000,"clientOrderId":"{CALLER}"}}"#
        )],
    );
    let sent = writes(&out);
    assert_eq!(sent.len(), 1, "{out:?}");
    let Action::Http(r) = sent[0] else { panic!() };
    assert!(r.url.ends_with("/api/v5/trade/order-algo"), "{}", r.url);
    let b = body(sent[0]);
    assert_eq!(b["algoClOrdId"], CALLER);
    assert_eq!(b["ordType"], "conditional");
    assert_eq!(b["slTriggerPx"], "36000");
    assert_eq!(b["reduceOnly"], true);
    assert!(b.get("clOrdId").is_none(), "{b}");
    reply(
        &mut e,
        sent[0],
        &envelope(&format!(
            r#"{{"algoId":"4183026532534071297","algoClOrdId":"{CALLER}","sCode":"0","sMsg":""}}"#
        )),
        6.,
    );
    assert!(
        prepared(&mut e, 6.)
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 1, .. })))
    );
}

#[test]
fn a_whole_position_take_profit_carries_the_caller_id() {
    let mut e = trading_engine();
    let out = place(
        &mut e,
        &[&format!(
            r#"{{"symbol":"BTCUSDT","type":"take_profit_market","side":"sell","amount":0,"price":42000,"clientOrderId":"{CALLER}"}}"#
        )],
    );
    let sent = writes(&out);
    assert_eq!(sent.len(), 1, "{out:?}");
    let b = body(sent[0]);
    assert_eq!(b["algoClOrdId"], CALLER);
    assert_eq!(b["closeFraction"], "1");
    assert_eq!(b["tpTriggerPx"], "42000");
}

/// OKX keeps one entire-position TP/SL algo, so the leg would join an algo whose
/// `algoClOrdId` is not the caller's. Refused before any write rather than dropped.
#[test]
fn a_caller_id_is_refused_where_its_full_leg_would_merge_into_one_algo() {
    let tp = format!(
        r#"{{"symbol":"BTCUSDT","type":"take_profit_market","side":"sell","amount":0,"price":42000,"clientOrderId":"{CALLER}"}}"#
    );
    let sl = r#"{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":36000}"#;
    let tp_plain = r#"{"symbol":"BTCUSDT","type":"take_profit_market","side":"sell","amount":0,"price":42000}"#;
    let sl_tagged = format!(
        r#"{{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":36000,"clientOrderId":"{CALLER}"}}"#
    );
    let cases: [(bool, Vec<&str>); 3] = [
        (true, vec![tp.as_str()]),
        (false, vec![tp.as_str(), sl]),
        (false, vec![tp_plain, sl_tagged.as_str()]),
    ];
    for (held, orders) in cases {
        let mut e = trading_engine();
        if held {
            e.store_mut().upsert_order(held_full_stop(None));
        }
        let out = place(&mut e, &orders);
        assert!(writes(&out).is_empty(), "{orders:?}: {out:?}");
        let error = refusal(&out);
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
        assert!(
            error
                .message
                .contains("keeps only one caller client order ID"),
            "{error:?}"
        );
    }
}

#[test]
fn other_stop_shapes_still_refuse_a_caller_id_before_any_write() {
    for shape in [
        // A trigger price that differs from the stop price is not one plain stop.
        r#""type":"stop_market","side":"sell","amount":0.1,"price":36000,"triggerPrice":35000"#,
        r#""type":"trailing_stop_market","side":"sell","amount":0.1,"price":36000"#,
        r#""type":"limit","side":"buy","amount":0.1,"price":38000,"stopLoss":36000"#,
        r#""type":"limit","side":"buy","amount":0.1,"price":38000,"triggerPrice":38500"#,
    ] {
        let mut e = trading_engine();
        let out = place(
            &mut e,
            &[&format!(
                r#"{{"symbol":"BTCUSDT",{shape},"clientOrderId":"{CALLER}"}}"#
            )],
        );
        assert!(writes(&out).is_empty(), "{shape}: {out:?}");
        assert_eq!(refusal(&out).outcome, Some(Outcome::NotSent), "{shape}");
    }
}

#[test]
fn a_stop_without_a_caller_id_keeps_its_generated_broker_id() {
    let mut e = trading_engine();
    let out = place(
        &mut e,
        &[r#"{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0.1,"price":36000}"#],
    );
    let sent = writes(&out);
    let id = body(sent[0])["algoClOrdId"].as_str().unwrap().to_owned();
    assert_eq!(id.len(), 32, "{id}");
    assert_ne!(id, CALLER);
}

/// The reverse join: a plain full leg would land under the held stop's caller ID, so
/// it would read as the caller's own. An SDK-generated (broker-prefixed) ID still joins.
#[test]
fn a_plain_full_leg_never_joins_an_algo_holding_a_caller_id() {
    let tp = r#"{"symbol":"BTCUSDT","type":"take_profit_market","side":"sell","amount":0,"price":42000}"#;
    let mut e = trading_engine();
    e.store_mut().upsert_order(held_full_stop(Some(CALLER)));
    let out = place(&mut e, &[tp]);
    assert!(writes(&out).is_empty(), "{out:?}");
    let error = refusal(&out);
    assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
    assert!(
        error
            .message
            .contains("keeps only one caller client order ID"),
        "{error:?}"
    );

    let mut e = trading_engine();
    e.store_mut()
        .upsert_order(held_full_stop(Some("4415b2ef965e42BCabcdefabcdefabcd")));
    let out = place(&mut e, &[tp]);
    let sent = writes(&out);
    assert_eq!(sent.len(), 1, "{out:?}");
    let Action::Http(r) = sent[0] else { panic!() };
    assert!(r.url.ends_with("/api/v5/trade/amend-algos"), "{}", r.url);
}

/// On a sub-broker account, a held leg minted under the default broker code (placed before
/// the code was set) is still the SDK's own, so a plain full leg joins it as before.
#[test]
fn a_sub_broker_account_still_joins_a_leg_minted_under_the_default_broker() {
    let tp = r#"{"symbol":"BTCUSDT","type":"take_profit_market","side":"sell","amount":0,"price":42000}"#;
    for (held, joins) in [
        ("4415b2ef965e42BCabcdefabcdefabcd", true),
        ("9ab882ede824SUDEabcdefabcdefabcd", true),
        (CALLER, false),
    ] {
        let mut e = trading_engine_with(
            FixtureOptions {
                key: Some("test-key".into()),
                secret: Some("test-secret".into()),
                passphrase: Some("test-passphrase".into()),
                broker_id: Some("9ab882ede824SUDE".into()),
                ..FixtureOptions::default()
            },
            |_| {},
        );
        e.store_mut().upsert_order(held_full_stop(Some(held)));
        let out = place(&mut e, &[tp]);
        assert_eq!(writes(&out).len(), usize::from(joins), "{held}: {out:?}");
        if !joins {
            assert_eq!(refusal(&out).outcome, Some(Outcome::NotSent), "{held}");
        }
    }
}
