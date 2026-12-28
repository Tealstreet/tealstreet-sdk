#![cfg(feature = "cryptocom")]
//! `extra.cryptocomBrokerId` from the account options reaches Crypto.com's create
//! `params.broker_id` through the registry; anything that is not a valid broker code
//! falls back to Tealstreet's `TEAL`.

use safe_cex_engine::model::PlaceOrderOpts;
use safe_cex_engine::test_support::prepared_actions;
use safe_cex_engine::{Action, Command, Engine, Event, Response, Venue};
use safe_cex_venues::{Visit, build};

const STAMP: f64 = 1_610_000_000_000.0;
const INSTRUMENTS: &str = r#"{"code":0,"result":{"data":[{"symbol":"BTCUSD-PERP","inst_type":"PERPETUAL_SWAP","tradable":true,"base_ccy":"BTC","quote_ccy":"USD","price_tick_size":"0.1","qty_tick_size":"0.001","quote_decimals":1,"quantity_decimals":3,"max_leverage":"50","underlying_symbol":"BTCUSD-INDEX"}]}}"#;
const TICKERS: &str = r#"{"code":0,"result":{"data":[{"i":"BTCUSD-PERP","b":"99","k":"101","a":"100","c":"0.01","v":"1","vv":"100"}]}}"#;
const BALANCE: &str = r#"{"code":0,"result":{"data":[{"total_margin_balance":"1000","total_available_balance":"950","total_initial_margin":"50","total_session_unrealized_pnl":"10"}]}}"#;
const EMPTY: &str = r#"{"code":0,"result":{"data":[]}}"#;
const MAIN: &str = "TEAL";
const SUB: &str = "TEAL_9IM7WW8Y";

/// Discovery, then one limit order; returns the `broker_id` of the create it releases.
struct PlacedBroker;
impl Visit for PlacedBroker {
    type Output = Option<String>;
    fn visit<V: Venue + 'static>(self, mut engine: Engine<V>) -> Self::Output {
        engine.start(STAMP);
        let mut now = STAMP;
        for step in 0..8 {
            let out = prepared_actions(&mut engine, now);
            if out.is_empty() {
                break;
            }
            now = STAMP + f64::from(step);
            for action in out {
                let Action::Http(http) = &action else {
                    continue;
                };
                let body = if http.url.contains("get-instruments") {
                    INSTRUMENTS
                } else if http.url.contains("get-tickers") {
                    TICKERS
                } else if http.url.contains("user-balance") {
                    BALANCE
                } else {
                    EMPTY
                };
                engine.handle(
                    now,
                    Event::HttpResponse {
                        request: http.id,
                        response: Response {
                            status: 200,
                            headers: "",
                            body,
                        },
                    },
                );
            }
        }
        let order: PlaceOrderOpts = serde_json::from_str(
            r#"{"symbol":"BTCUSD-PERP","type":"limit","side":"buy","amount":0.002,"price":90}"#,
        )
        .unwrap();
        engine.handle(
            now + 1.,
            Event::Command(Command::PlaceOrders {
                command: 9,
                orders: vec![order],
            }),
        );
        prepared_actions(&mut engine, now + 1.)
            .iter()
            .find_map(|action| match action {
                Action::Http(http) if http.url.ends_with("/private/create-order") => {
                    let body: serde_json::Value =
                        serde_json::from_str(http.body.as_deref().unwrap()).unwrap();
                    Some(body["params"]["broker_id"].as_str().map(str::to_owned))
                }
                _ => None,
            })
            .expect("a create-order")
    }
}

fn placed(extra: serde_json::Value) -> Option<String> {
    let input = serde_json::json!({
        "key": "primary-key",
        "secret": "primary-material",
        "extra": extra,
    });
    build(
        "cryptocom",
        serde_json::from_value(input).unwrap(),
        Some(safe_cex_engine::test_support::seeded_entropy(7)),
        PlacedBroker,
    )
    .unwrap()
}

#[test]
fn a_valid_sub_broker_code_reaches_the_create_and_its_absence_sends_teal() {
    assert_eq!(
        placed(serde_json::json!({"cryptocomBrokerId": SUB})).as_deref(),
        Some(SUB)
    );
    assert_eq!(placed(serde_json::json!({})).as_deref(), Some(MAIN));
}

#[test]
fn an_absent_or_invalid_sub_broker_code_sends_teal() {
    for extra in [
        serde_json::json!({}),
        serde_json::json!({"cryptocomBrokerId": null}),
        serde_json::json!({"cryptocomBrokerId": ""}),
        serde_json::json!({"cryptocomBrokerId": "TEAL-9IM7WW8Y"}),
        serde_json::json!({"cryptocomBrokerId": "T".repeat(33)}),
    ] {
        assert_eq!(placed(extra.clone()).as_deref(), Some(MAIN), "{extra}");
    }
}
