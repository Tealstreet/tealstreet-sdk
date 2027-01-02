//! What waits behind an opening order that is never answered (TEAL-1372).
use super::Harness;
use safe_cex_engine::Method;
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out};
const COINS: [Held<'static>; 2] = [
    Held {
        symbol: "BTCUSDT",
        size: 1.,
        price: 100.,
        resting: "501",
    },
    Held {
        symbol: "ETHUSDT",
        size: 1.,
        price: 100.,
        resting: "502",
    },
];

#[test]
#[ignore = "TEAL-1372: still waits behind the opening"]
fn every_way_out_passes_an_unanswered_opening() {
    let ready = || {
        let h = Harness::new();
        (h.engine, h.now)
    };
    let seen = getting_out(COINS, ready, |r| {
        let data = match r.url.as_str() {
            url if url.contains("getPositionMode") => r#"{"positionMode":0}"#,
            url if url.contains("getMarginMode") => r#"{"marginMode":"CROSS"}"#,
            url if url.contains("getCrossUserLeverage") => r#"{"leverage":"10"}"#,
            _ => r#"{"items":[],"totalPage":1}"#,
        };
        (r.method == Method::Get).then(|| format!(r#"{{"code":"200000","data":{data}}}"#))
    });
    assert_gets_out(&seen);
}
