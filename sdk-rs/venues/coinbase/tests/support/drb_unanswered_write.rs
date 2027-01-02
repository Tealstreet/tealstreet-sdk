//! What waits behind an opening order that is never answered (TEAL-1372).
use super::{SYMBOL, engine, fixtures, packet};
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out};
use serde_json::json;
const COINS: [Held<'static>; 2] = [
    Held {
        symbol: SYMBOL,
        size: 0.01,
        price: 65000.,
        resting: "501",
    },
    Held {
        symbol: "ETH_USDC-PERPETUAL",
        size: 0.01,
        price: 65000.,
        resting: "502",
    },
];

#[test]
#[ignore = "TEAL-1372: still waits behind the opening"]
fn every_way_out_passes_an_unanswered_opening() {
    let seen = getting_out(
        COINS,
        || (engine(), 1000.),
        |r| {
            r.body.as_ref()?;
            let call = packet(r);
            let method = call["method"].as_str()?;
            let result = match method {
                "public/auth" => fixtures()["auth"].clone(),
                read if read.contains("/get_") => json!([]),
                _ => return None,
            };
            Some(json!({"jsonrpc":"2.0","id":call["id"],"result":result}).to_string())
        },
    );
    assert_gets_out(&seen);
}
