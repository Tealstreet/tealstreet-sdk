//! What waits behind an opening order that is never answered (TEAL-1372).
#[allow(dead_code)]
mod support;
use safe_cex_engine::Method;
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out};
const COINS: [Held<'static>; 2] = [
    Held {
        symbol: "E-BTC-USDT",
        size: 0.003,
        price: 2000.,
        resting: "501",
    },
    Held {
        symbol: "E-ETH-USDT",
        size: 0.003,
        price: 2000.,
        resting: "502",
    },
];

#[test]
#[ignore = "TEAL-1372: still waits behind the opening"]
fn every_way_out_passes_an_unanswered_opening() {
    let ready = || {
        let h = support::trading::Harness::new();
        (h.e, h.now)
    };
    let seen = getting_out(COINS, ready, |r| {
        (r.method == Method::Get).then(|| r#"{"code":"0","data":[]}"#.into())
    });
    assert_gets_out(&seen);
}
