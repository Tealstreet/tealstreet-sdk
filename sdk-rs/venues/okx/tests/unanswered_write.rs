//! What waits behind an opening order that is never answered (TEAL-1372).
#[allow(dead_code)]
mod support;
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out};

use safe_cex_engine::Method;
const COINS: [Held<'static>; 2] = [
    Held {
        symbol: "BTCUSDT",
        size: 1.,
        price: 40000.,
        resting: "501",
    },
    Held {
        symbol: "ETHUSDT",
        size: 1.,
        price: 40000.,
        resting: "502",
    },
];
#[test]
fn every_way_out_passes_an_unanswered_opening() {
    let seen = getting_out(
        COINS,
        || (support::trading_engine(), 1_000.),
        |r| (r.method == Method::Get).then(|| support::envelope("")),
    );
    assert_gets_out(&seen);
}
