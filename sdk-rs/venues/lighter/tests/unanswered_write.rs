//! What waits behind an opening order that is never answered (TEAL-1372).
#[allow(dead_code)]
mod support;
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out};
use serde_json::json;
const COINS: [Held<'static>; 2] = [
    Held {
        symbol: "ETH",
        size: 1.,
        price: 100.,
        resting: "501",
    },
    Held {
        symbol: "BTC",
        size: 1.,
        price: 200.,
        resting: "502",
    },
];

#[test]
#[ignore = "TEAL-1372: still waits behind the opening"]
fn every_way_out_passes_an_unanswered_opening() {
    let ready = || (support::ready().0, support::NOW);
    let seen = getting_out(COINS, ready, |r| {
        if r.url.contains("nextNonce") {
            return Some(r#"{"code":200,"nonce":10}"#.into());
        }
        if r.url.contains("accountLimits") {
            return Some(r#"{"code":200,"user_tier_name":"plus"}"#.into());
        }
        if r.url.contains("/account?") {
            let approval = json!({"account_index":158385,"approval_expiry":support::NOW as u64 + 100_000,
                "max_perps_taker_fee":300,"max_perps_maker_fee":0});
            return Some(
                json!({"code":200,"accounts":[{"approved_integrators":[approval]}]}).to_string(),
            );
        }
        (!r.url.contains("sendTx")).then(|| r#"{"code":200,"orders":[]}"#.into())
    });
    assert_gets_out(&seen);
}
