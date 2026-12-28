//! Every create carries a broker code in its signed `params.broker_id`: the
//! account's sub-broker code when it is a valid one, else Tealstreet's `TEAL`.
mod support;
use safe_cex_engine::model::PlaceOrderOpts;
use safe_cex_engine::{Command, Event};
use support::*;

const MAIN: &str = "TEAL";
const SUB: &str = "TEAL_9IM7WW8Y";

fn harness(broker_id: Option<&str>) -> Harness {
    let mut h = Harness::with_policy(
        fixture::Options {
            broker_id: broker_id.map(Into::into),
            ..Harness::options()
        },
        safe_cex_engine::PublicFeedPolicy::Direct,
    );
    h.load();
    h
}

fn order(text: &str) -> PlaceOrderOpts {
    serde_json::from_str(text).unwrap()
}

/// The `params` of the create sent for `opts` on `path`, and the signed text.
fn created(broker_id: Option<&str>, opts: PlaceOrderOpts, path: &str) -> serde_json::Value {
    let mut h = harness(broker_id);
    h.event(Event::Command(Command::PlaceOrders {
        command: 1,
        orders: vec![opts],
    }));
    let request = h.http(path);
    let body: serde_json::Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    body["params"].clone()
}

/// A limit on `private/create-order` and a stop on `private/advanced/create-order`.
fn every_create(broker_id: Option<&str>) -> Vec<serde_json::Value> {
    vec![
        created(
            broker_id,
            order(
                r#"{"symbol":"BTCUSD-PERP","type":"limit","side":"buy","amount":0.002,"price":90}"#,
            ),
            "/private/create-order",
        ),
        created(
            broker_id,
            order(r#"{"symbol":"BTCUSD-PERP","type":"market","side":"sell","amount":0.002}"#),
            "/private/create-order",
        ),
        created(
            broker_id,
            order(
                r#"{"symbol":"BTCUSD-PERP","type":"stop_market","side":"sell","amount":0.002,"price":80,"reduceOnly":true}"#,
            ),
            "/private/advanced/create-order",
        ),
    ]
}

#[test]
fn an_order_without_an_override_is_tagged_teal() {
    for params in every_create(None) {
        assert_eq!(params["broker_id"], MAIN, "{params}");
    }
}

#[test]
fn a_valid_sub_broker_code_replaces_teal_on_every_create() {
    for params in every_create(Some(SUB)) {
        assert_eq!(params["broker_id"], SUB, "{params}");
    }
}

#[test]
fn an_invalid_override_never_reaches_the_venue() {
    let too_long = "T".repeat(33);
    for bad in [
        "",
        "TEAL 9IM7WW8Y",
        "TEAL-9IM7WW8Y",
        "TEAL\"x",
        "TEÄL",
        too_long.as_str(),
    ] {
        for params in every_create(Some(bad)) {
            assert_eq!(params["broker_id"], MAIN, "{bad:?}: {params}");
        }
    }
}
