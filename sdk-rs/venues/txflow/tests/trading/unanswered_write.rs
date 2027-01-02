//! What waits behind an opening order that is never answered (TEAL-1372).
use super::{NOW, engine};
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out};
use serde_json::{Value, json};
const COINS: [Held<'static>; 2] = [
    Held {
        symbol: "BTC-USDC",
        size: 0.01,
        price: 50000.,
        resting: "501",
    },
    Held {
        symbol: "ETH-USDC",
        size: 0.01,
        price: 50000.,
        resting: "502",
    },
];

#[test]
#[ignore = "TEAL-1372: still waits behind the opening"]
fn every_way_out_passes_an_unanswered_opening() {
    let ready = || (engine(), NOW + 1000.);
    let seen = getting_out(COINS, ready, |r| {
        let body: Value = serde_json::from_str(r.body.as_deref().unwrap_or("{}")).unwrap();
        if body["type"] == "approvedAgents" {
            let agent = json!({"agentAddress":"0xe239cdc5fbe977a8a141b72194d3cf8c41bc5bc6","agentName":"fixture"});
            return Some(
                json!({"success":true,"code":0,"data":{"user":body["user"],"agents":[agent]}})
                    .to_string(),
            );
        }
        (!r.url.ends_with("/exchange")).then(|| r#"{"success":true,"code":0,"data":[]}"#.into())
    });
    assert_gets_out(&seen);
}
