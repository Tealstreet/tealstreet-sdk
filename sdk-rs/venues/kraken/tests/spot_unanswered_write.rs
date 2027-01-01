//! What waits behind a spot buy that is never answered (TEAL-1372).
#[allow(dead_code)]
mod spot_support;
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out};
const COINS: [Held<'static>; 2] = [
    Held {
        symbol: "XBT/USD",
        size: 1.,
        price: 100.,
        resting: "O-501",
    },
    Held {
        symbol: "ETH/USD",
        size: 1.,
        price: 50.,
        resting: "O-502",
    },
];

#[test]
#[ignore = "TEAL-1372: still waits behind the opening"]
fn every_way_out_passes_an_unanswered_opening() {
    let ready = || (spot_support::ready(false).0, spot_support::NOW);
    let seen = getting_out(COINS, ready, |r| {
        r.url.ends_with("Orders").then(|| spot_support::OPEN.into())
    });
    assert_gets_out(&seen);
}
