//! TEAL-19 (c): OKX places attached TP/SL as standalone algos, so cancelling an
//! unfilled entry also cancels its legs. A partly filled entry keeps them.
#![allow(dead_code)]
mod support;

use safe_cex_engine::model::*;
use safe_cex_engine::{Action, Command, Engine, Event, Method, Notice};
use safe_cex_venue_okx::Okx;
use support::*;

const OWNER: u32 = 19;
const LINK: &str = "4415b2ef965e42BCAbCdEfGhIjKlMnO";

fn order(id: &str, kind: OrderType, client: Option<String>, filled: f64) -> Order {
    let leg = kind != OrderType::Limit;
    Order {
        id: id.into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind,
        side: if leg { OrderSide::Sell } else { OrderSide::Buy },
        price: 38000.,
        amount: 1.,
        filled,
        remaining: 1. - filled,
        reduce_only: leg,
        close: None,
        client_order_id: client,
        time_in_force: Some(TimeInForce::GoodTillCancel),
        last_update: 4.,
        trigger_type: leg.then_some(StopTriggerType::LastPrice),
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}

/// A linked bracket: entry `1`, stop algo `2`, take-profit algo `3`.
fn bracket(filled: f64) -> Engine<Okx> {
    let mut e = trading_engine();
    let store = e.store_mut();
    store.upsert_order(order(
        "1",
        OrderType::Limit,
        Some(format!("{LINK}e")),
        filled,
    ));
    store.upsert_order(order(
        "2_sl",
        OrderType::StopLoss,
        Some(format!("{LINK}s")),
        0.,
    ));
    store.upsert_order(order(
        "3_tp",
        OrderType::TakeProfit,
        Some(format!("{LINK}t")),
        0.,
    ));
    e
}

fn cancel(e: &mut Engine<Okx>, ids: &[&str]) -> Vec<Action> {
    e.handle(
        5.,
        Event::Command(Command::CancelOrders {
            command: OWNER,
            ids: ids.iter().map(|id| (*id).to_owned()).collect(),
        }),
    );
    prepared(e, 5.)
}

fn request(out: &[Action]) -> &safe_cex_engine::HttpRequest {
    out.iter()
        .find_map(|a| match a {
            Action::Http(r) if !r.url.contains("orders-pending") || r.method != Method::Get => {
                Some(r)
            }
            _ => None,
        })
        .expect("next call")
}

fn ok_cancel(e: &mut Engine<Okx>, out: &[Action], now: f64) -> Vec<Action> {
    let r = request(out);
    let mut rows: Vec<serde_json::Value> =
        serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
    for row in &mut rows {
        row["sCode"] = "0".into();
        row["sMsg"] = "".into();
    }
    let action = Action::Http(r.clone());
    reply(
        e,
        &action,
        &serde_json::json!({"code":"0","data":rows}).to_string(),
        now,
    );
    prepared(e, now)
}

fn entry_state(e: &mut Engine<Okx>, out: &[Action], state: &str, filled: &str) -> Vec<Action> {
    let r = request(out);
    assert_eq!(
        r.method,
        Method::Get,
        "the fill is read after the entry cancel"
    );
    assert!(
        r.url.contains("/api/v5/trade/order?") && r.url.contains("ordId=1"),
        "{}",
        r.url
    );
    let row = format!(
        r#"{{"instId":"BTC-USDT-SWAP","ordId":"1","clOrdId":"{LINK}e","state":"{state}","accFillSz":"{filled}","sz":"1","side":"buy","ordType":"limit"}}"#
    );
    let action = Action::Http(r.clone());
    reply(e, &action, &envelope(&row), 6.);
    prepared(e, 6.)
}

fn done(out: &[Action]) -> bool {
    out.iter().any(|a| {
        matches!(
            a,
            Action::Notice(Notice::CommandDone { command: OWNER, .. })
        )
    })
}

fn failed(out: &[Action]) -> Option<String> {
    out.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed {
            command: OWNER,
            error,
        }) => Some(error.message.clone()),
        _ => None,
    })
}

#[test]
fn a_bracket_entry_and_its_legs_share_one_link() {
    let mut e = trading_engine();
    e.handle(
        5.,
        Event::Command(Command::PlaceOrders {
            command: OWNER,
            orders: vec![
                serde_json::from_str(
                    r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":38000,"stopLoss":36000,"takeProfit":42000}"#,
                )
                .unwrap(),
            ],
        }),
    );
    let out = prepared(&mut e, 5.);
    let entry: Vec<serde_json::Value> =
        serde_json::from_str(request(&out).body.as_deref().unwrap()).unwrap();
    let entry_id = entry[0]["clOrdId"].as_str().unwrap().to_owned();
    assert_eq!(entry_id.len(), 32);
    let link = entry_id.strip_suffix('e').expect("entry marker");
    let action = Action::Http(request(&out).clone());
    reply(
        &mut e,
        &action,
        &envelope(r#"{"ordId":"1","sCode":"0","sMsg":""}"#),
        6.,
    );
    let out = prepared(&mut e, 6.);
    let stop: serde_json::Value =
        serde_json::from_str(request(&out).body.as_deref().unwrap()).unwrap();
    assert_eq!(stop["algoClOrdId"], format!("{link}s"));
    let action = Action::Http(request(&out).clone());
    reply(
        &mut e,
        &action,
        &envelope(r#"{"algoId":"2","sCode":"0","sMsg":""}"#),
        7.,
    );
    let out = prepared(&mut e, 7.);
    let take: serde_json::Value =
        serde_json::from_str(request(&out).body.as_deref().unwrap()).unwrap();
    assert_eq!(take["algoClOrdId"], format!("{link}t"));
}

#[test]
fn cancelling_an_unfilled_entry_cancels_its_legs() {
    let mut e = bracket(0.);
    let out = cancel(&mut e, &["1"]);
    assert!(request(&out).url.ends_with("/cancel-batch-orders"));
    let out = ok_cancel(&mut e, &out, 6.);
    let out = entry_state(&mut e, &out, "canceled", "0");
    let legs = request(&out);
    assert!(legs.url.ends_with("/cancel-algos"), "{}", legs.url);
    let rows: Vec<serde_json::Value> = serde_json::from_str(legs.body.as_deref().unwrap()).unwrap();
    let ids: Vec<_> = rows.iter().map(|r| r["algoId"].as_str().unwrap()).collect();
    assert_eq!(ids, ["2", "3"]);
    let out = ok_cancel(&mut e, &out, 7.);
    assert!(done(&out), "{out:?}");
}

#[test]
fn a_fill_the_store_has_not_seen_keeps_the_legs() {
    let mut e = bracket(0.);
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let out = entry_state(&mut e, &out, "canceled", "0.4");
    assert!(
        !out.iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/cancel-algos"))),
        "a partly filled entry keeps its legs"
    );
    assert!(done(&out), "{out:?}");
}

#[test]
fn a_known_partial_fill_never_reads_or_cancels_the_legs() {
    let mut e = bracket(0.4);
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    assert!(done(&out), "{out:?}");
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))));
}

#[test]
fn a_leg_that_stays_open_is_named() {
    let mut e = bracket(0.);
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let out = entry_state(&mut e, &out, "canceled", "0");
    let r = request(&out).clone();
    let body = r#"{"code":"1","msg":"","data":[{"algoId":"2","sCode":"0","sMsg":""},{"algoId":"3","sCode":"51000","sMsg":"Parameter error"}]}"#;
    reply(&mut e, &Action::Http(r), body, 7.);
    let out = prepared(&mut e, 7.);
    let message = failed(&out).expect("a visible failure");
    assert!(
        message.contains("take-profit") && message.contains("3_tp"),
        "{message}"
    );
}

#[test]
fn legs_cancelled_in_the_same_command_are_not_cancelled_twice() {
    let mut e = bracket(0.);
    let out = cancel(&mut e, &["1", "2_sl", "3_tp"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let out = ok_cancel(&mut e, &out, 7.);
    assert!(done(&out), "{out:?}");
}

#[test]
fn an_unlinked_entry_cancel_is_unchanged() {
    let mut e = trading_engine();
    e.store_mut().upsert_order(order(
        "1",
        OrderType::Limit,
        Some("4415b2ef965e42BCrandomrandom1234".into()),
        0.,
    ));
    e.store_mut().upsert_order(order(
        "2_sl",
        OrderType::StopLoss,
        Some("4415b2ef965e42BCrandomrandom123s".into()),
        0.,
    ));
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    assert!(done(&out), "{out:?}");
}

#[test]
fn a_live_entry_after_its_cancel_names_the_legs_it_keeps() {
    let mut e = bracket(0.);
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let out = entry_state(&mut e, &out, "live", "0");
    assert!(
        !out.iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/cancel-algos")))
    );
    let message = failed(&out).expect("a visible failure");
    assert!(
        message.contains("stop-loss 2_sl") && message.contains("take-profit 3_tp"),
        "{message}"
    );
}

#[test]
fn a_lost_fill_read_names_the_legs_it_keeps() {
    let mut e = bracket(0.);
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let read = request(&out).clone();
    assert_eq!(read.method, Method::Get);
    e.handle(
        6.,
        Event::HttpFailed {
            request: read.id,
            error: "connection reset",
        },
    );
    let out = prepared(&mut e, 6.);
    assert!(
        !out.iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/cancel-algos")))
    );
    let message = failed(&out).expect("a visible failure");
    assert!(
        message.contains("stop-loss 2_sl") && message.contains("take-profit 3_tp"),
        "{message}"
    );
}
