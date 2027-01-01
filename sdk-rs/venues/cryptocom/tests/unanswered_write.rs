//! What waits behind an opening order that is never answered (TEAL-1372).
#[allow(dead_code)]
mod support;
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out};
const COINS: [Held<'static>; 2] = [
    Held {
        symbol: "BTCUSD-PERP",
        size: 1.,
        price: 100.,
        resting: "501",
    },
    Held {
        symbol: "ETHUSD-PERP",
        size: 1.,
        price: 100.,
        resting: "502",
    },
];

#[test]
#[ignore = "TEAL-1372: still waits behind the opening"]
fn every_way_out_passes_an_unanswered_opening() {
    let ready = || {
        let mut h = support::Harness::new();
        h.load();
        (h.engine, h.now)
    };
    let seen = getting_out(COINS, ready, |r| {
        let read = r.url.contains("/get-") || r.url.contains("user-balance");
        read.then(|| r#"{"code":0,"result":{"data":[]}}"#.into())
    });
    assert_gets_out(&seen);
}
