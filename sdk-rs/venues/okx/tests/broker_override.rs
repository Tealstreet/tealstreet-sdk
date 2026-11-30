#![allow(dead_code)]
//! A per-account broker code (an OKX sub-broker) replaces the main code in every
//! create's `tag` and generated client id, and anything that is not a valid OKX
//! tag falls back to the main code rather than reaching the venue.
mod support;

use safe_cex_engine::model::PlaceOrderOpts;
use safe_cex_engine::{Action, Command, Engine, Event};
use safe_cex_venue_okx::Okx;
use support::*;

const MAIN: &str = "4415b2ef965e42BC";
const SUB: &str = "9ab882ede824SUDE";

fn account(broker_id: Option<&str>) -> Engine<Okx> {
    trading_engine_with(
        FixtureOptions {
            key: Some("test-key".into()),
            secret: Some("test-secret".into()),
            passphrase: Some("test-passphrase".into()),
            broker_id: broker_id.map(Into::into),
            ..FixtureOptions::default()
        },
        |_| {},
    )
}

fn order(text: &str) -> PlaceOrderOpts {
    serde_json::from_str(text).unwrap()
}

/// Every create body sent for `orders`, one JSON object per leg.
fn created_legs(e: &mut Engine<Okx>, orders: Vec<PlaceOrderOpts>) -> Vec<serde_json::Value> {
    e.handle(
        5.0,
        Event::Command(Command::PlaceOrders { command: 1, orders }),
    );
    let mut legs = Vec::new();
    for action in prepared(e, 5.0) {
        let Action::Http(r) = &action else { continue };
        if !(r.url.ends_with("/batch-orders")
            || r.url.ends_with("/trade/order")
            || r.url.ends_with("/order-algo"))
        {
            continue;
        }
        match serde_json::from_str(r.body.as_deref().unwrap()).unwrap() {
            serde_json::Value::Array(rows) => legs.extend(rows),
            row => legs.push(row),
        }
    }
    legs
}

fn generated_id(leg: &serde_json::Value) -> &str {
    leg["clOrdId"]
        .as_str()
        .or_else(|| leg["algoClOrdId"].as_str())
        .expect("a generated client id")
}

/// A two-leg batch-orders write, then (on a fresh account, since the algo create
/// waits behind that write) a stop on order-algo.
fn every_create(broker_id: Option<&str>) -> Vec<serde_json::Value> {
    let mut legs = created_legs(
        &mut account(broker_id),
        vec![
            order(r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":38000}"#),
            order(r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":37000}"#),
        ],
    );
    legs.extend(created_legs(
        &mut account(broker_id),
        vec![order(
            r#"{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":1,"price":36000}"#,
        )],
    ));
    legs
}

#[test]
fn a_valid_sub_broker_code_tags_every_leg_and_prefixes_every_generated_id() {
    let legs = every_create(Some(SUB));
    assert_eq!(legs.len(), 3, "{legs:?}");
    for leg in &legs {
        assert_eq!(leg["tag"], SUB, "{leg}");
        let id = generated_id(leg);
        assert!(id.starts_with(SUB) && id.len() <= 32, "{id}");
    }
}

#[test]
fn an_absent_override_keeps_the_main_code() {
    for leg in every_create(None) {
        assert_eq!(leg["tag"], MAIN, "{leg}");
        assert!(generated_id(&leg).starts_with(MAIN));
    }
}

#[test]
fn an_invalid_override_never_reaches_the_venue() {
    let too_long = format!("{SUB}X");
    for bad in [
        "",
        "9ab882ede824SUD-",
        "9ab882ede824SUD ",
        "ab\"cd",
        "sübroker",
        too_long.as_str(),
    ] {
        let legs = every_create(Some(bad));
        assert_eq!(legs.len(), 3, "{bad:?}: {legs:?}");
        for leg in &legs {
            assert_eq!(leg["tag"], MAIN, "{bad:?}: {leg}");
            assert!(generated_id(leg).starts_with(MAIN), "{bad:?}: {leg}");
        }
    }
}

#[test]
fn a_caller_client_id_is_kept_and_only_the_tag_follows_the_override() {
    let mut e = account(Some(SUB));
    let legs = created_legs(
        &mut e,
        vec![order(
            r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":38000,"clientOrderId":"Pinned1"}"#,
        )],
    );
    assert_eq!(legs.len(), 1);
    assert_eq!(legs[0]["tag"], SUB);
    assert_eq!(legs[0]["clOrdId"], "Pinned1");
}
