#![cfg(feature = "okx")]
//! `extra.okxBrokerId` from the account options reaches the OKX create `tag` through
//! the registry, and anything that is not a valid OKX tag falls back to the main code.

use safe_cex_engine::model::PlaceOrderOpts;
use safe_cex_engine::test_support::prepared_actions;
use safe_cex_engine::{Action, Command, Engine, Event, Response, Venue};
use safe_cex_venues::{Visit, build};

const STAMP: f64 = 1_709_209_849_123.9;
const MARKET: &str = r#"{"instId":"BTC-USDT-SWAP","instType":"SWAP","ctType":"linear","ctVal":"0.01","ctValCcy":"BTC","settleCcy":"USDT","state":"live","lotSz":"0.01","tickSz":"0.1","minSz":"0.01","maxLmtSz":"1000","maxMktSz":"1000","lever":"100"}"#;
const MAIN: &str = "4415b2ef965e42BC";
const SUB: &str = "9ab882ede824SUDE";

/// Discovery, then one limit order; returns the `tag` of the create it releases.
struct PlacedTag;
impl Visit for PlacedTag {
    type Output = String;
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
                if let Action::WsConnect { socket, url, .. } = &action
                    && (url.ends_with("/private") || url.ends_with("/business"))
                {
                    engine.handle(now, Event::WsOpened { socket: *socket });
                }
                let Action::Http(http) = &action else {
                    continue;
                };
                let body = if http.url.contains("instruments") {
                    let row = if http.url.contains("instType=FUTURES") {
                        MARKET.replace("BTC-USDT-SWAP", "BTC-USDT-261225").replace(
                            "\"instType\":\"SWAP\"",
                            "\"instType\":\"FUTURES\",\"ruleType\":\"xperp\"",
                        )
                    } else {
                        MARKET.into()
                    };
                    format!(r#"{{"code":"0","data":[{row}]}}"#)
                } else if http.url.contains("/account/config") {
                    r#"{"code":"0","data":[{"posMode":"net_mode","acctLv":"2"}]}"#.into()
                } else if http.url.contains("account-position-risk") {
                    r#"{"code":"0","data":[{"balData":[{"ccy":"USDT","eq":"5000"}]}]}"#.into()
                } else {
                    r#"{"code":"0","data":[]}"#.into()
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
            r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":38000}"#,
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
                    Some(rows[0]["tag"].as_str().unwrap().to_owned())
                }
                _ => None,
            })
            .unwrap_or_default()
    }
}

fn placed_tag(venue: &str, extra: serde_json::Value) -> String {
    let input = serde_json::json!({"key":"primary-key","secret":"primary-material","passphrase":"primary-pass","extra":extra});
    build(
        venue,
        serde_json::from_value(input).unwrap(),
        Some(safe_cex_engine::test_support::seeded_entropy(7)),
        PlacedTag,
    )
    .unwrap()
}

// One registry arm builds all four aliases; the EEA pair also needs the private
// config handshake this discovery does not answer, so it is not driven here.
#[test]
fn a_valid_override_tags_creates_and_its_absence_keeps_the_main_code() {
    for venue in ["okx", "okxdemo"] {
        assert_eq!(
            placed_tag(venue, serde_json::json!({"okxBrokerId": SUB})),
            SUB,
            "{venue}"
        );
        assert_eq!(placed_tag(venue, serde_json::json!({})), MAIN, "{venue}");
    }
}

#[test]
fn an_absent_or_invalid_override_tags_creates_with_the_main_code() {
    for extra in [
        serde_json::json!({}),
        serde_json::json!({"okxBrokerId": null}),
        serde_json::json!({"okxBrokerId": ""}),
        serde_json::json!({"okxBrokerId": "9ab882ede824SUDE0"}),
        serde_json::json!({"okxBrokerId": "9ab8-2ede824SUDE"}),
    ] {
        assert_eq!(placed_tag("okx", extra.clone()), MAIN, "{extra}");
    }
}
