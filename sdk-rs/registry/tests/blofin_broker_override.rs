#![cfg(feature = "blofin")]
//! `extra.blofinBrokerId` from the account options reaches BloFin's create
//! `brokerId` through the registry (TEAL-634); an absent or invalid one keeps ours,
//! and the generated `clientOrderId` keeps our prefix either way.

use safe_cex_engine::model::PlaceOrderOpts;
use safe_cex_engine::test_support::prepared_actions;
use safe_cex_engine::{Action, Command, Engine, Event, Response, Venue};
use safe_cex_venues::{Visit, build};

const STAMP: f64 = 1_709_209_849_123.9;
const MAIN: &str = "b3cdedc0a20880ba";
const AFFILIATE: &str = "AffiliateBroker02";
const INSTRUMENT: &str = r#"{"code":"0","data":[{"instId":"BTC-USDT","instType":"SWAP","contractType":"linear","baseCurrency":"BTC","quoteCurrency":"USDT","state":"live","contractValue":"0.001","minSize":"0.1","lotSize":"0.1","tickSize":"0.1","maxLimitSize":"1000","maxMarketSize":"500","maxLeverage":"150"}]}"#;
const TICKER: &str = r#"{"code":"0","data":[{"instId":"BTC-USDT","last":"60000","open24h":"59000","bidPrice":"59999","askPrice":"60001","volCurrency24h":"1","vol24h":"60000"}]}"#;

/// Discovery, then one limit order; returns the create's `brokerId` and `clientOrderId`.
struct Placed;
impl Visit for Placed {
    type Output = (Option<String>, String);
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
                let body = if http.url.contains("instruments") {
                    INSTRUMENT.into()
                } else if http.url.contains("tickers") {
                    TICKER.into()
                } else if http.url.contains("margin-mode") {
                    r#"{"code":"0","data":{"marginMode":"cross"}}"#.into()
                } else if http.url.contains("position-mode") {
                    r#"{"code":"0","data":{"positionMode":"net_mode"}}"#.into()
                } else if http.url.contains("balances") {
                    r#"{"code":"0","data":[{"currency":"USDT","balance":"1010","available":"1000","frozen":"10"}]}"#.into()
                } else {
                    r#"{"code":"0","data":[]}"#.to_string()
                };
                engine.handle(
                    now,
                    Event::HttpResponse {
                        request: http.id,
                        response: Response {
                            status: 200,
                            headers: "",
                            body: &body,
                        },
                    },
                );
            }
        }
        let order: PlaceOrderOpts = serde_json::from_str(
            r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":50000}"#,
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
                Action::Http(http) if http.url.ends_with("/batch-orders") => {
                    let rows: serde_json::Value =
                        serde_json::from_str(http.body.as_deref().unwrap()).unwrap();
                    Some((
                        rows[0]["brokerId"].as_str().map(str::to_owned),
                        rows[0]["clientOrderId"].as_str().unwrap().to_owned(),
                    ))
                }
                _ => None,
            })
            .expect("a batch-orders create")
    }
}

fn placed(extra: serde_json::Value) -> (Option<String>, String) {
    let input = serde_json::json!({
        "key": "primary-key",
        "secret": "primary-material",
        "passphrase": "primary-pass",
        "brokerAttribution": true,
        "extra": extra,
    });
    build(
        "blofin",
        serde_json::from_value(input).unwrap(),
        Some(safe_cex_engine::test_support::seeded_entropy(7)),
        Placed,
    )
    .unwrap()
}

#[test]
fn a_referred_accounts_broker_id_is_the_create_broker_id_and_the_prefix_stays_ours() {
    let (broker, client) = placed(serde_json::json!({ "blofinBrokerId": AFFILIATE }));
    assert_eq!(broker.as_deref(), Some(AFFILIATE));
    assert!(client.starts_with(MAIN), "{client}");
}

#[test]
fn an_absent_or_invalid_broker_id_keeps_ours() {
    for extra in [
        serde_json::json!({}),
        serde_json::json!({ "blofinBrokerId": null }),
        serde_json::json!({ "blofinBrokerId": "" }),
        serde_json::json!({ "blofinBrokerId": "has space" }),
        serde_json::json!({ "blofinBrokerId": "A".repeat(33) }),
    ] {
        let (broker, client) = placed(extra.clone());
        assert_eq!(broker.as_deref(), Some(MAIN), "{extra}");
        assert!(client.starts_with(MAIN), "{extra}: {client}");
    }
}
