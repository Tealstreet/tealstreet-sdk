//! What waits behind an opening order that is never answered (TEAL-1372).
use super::{NOW, boot_with_catalog};
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out};
const COINS: [Held<'static>; 2] = [
    Held {
        symbol: "BTC_USDT_PERP",
        size: 1.,
        price: 100.,
        resting: "501",
    },
    Held {
        symbol: "ETH_USDT_PERP",
        size: 1.,
        price: 100.,
        resting: "502",
    },
];
const CATALOG: &str = r#"{"r":[{"i":"BTC_USDT_Perp","ih":"0x030501","b":"BTC","q":"USDT","k":"PERPETUAL","ts":"0.1","ms":"0.001","mp":"1000","bd":9,"qd":6},{"i":"ETH_USDT_Perp","ih":"0x030401","b":"ETH","q":"USDT","k":"PERPETUAL","ts":"0.1","ms":"0.001","mp":"1000","bd":9,"qd":6}]}"#;

#[test]
#[ignore = "TEAL-1372: still waits behind the opening"]
fn every_way_out_passes_an_unanswered_opening() {
    let ready = || (boot_with_catalog(CATALOG).0, NOW + 10.);
    let seen = getting_out(COINS, ready, |r| {
        let reads = [
            "open_orders",
            "positions",
            "summary",
            "get_",
            "order_history",
        ];
        let read = reads.iter().any(|part| r.url.contains(part));
        read.then(|| r#"{"r":[],"result":[],"results":[]}"#.into())
    });
    assert_gets_out(&seen);
}
