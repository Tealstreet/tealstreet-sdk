//! What waits behind an opening order that is never answered (TEAL-1372).
use super::{NOW, ready};
use safe_cex_engine::Method;
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out};
const COINS: [Held<'static>; 2] = [
    Held {
        symbol: "BTCUSDT",
        size: 0.1,
        price: 60000.,
        resting: "501",
    },
    Held {
        symbol: "ETHUSDT",
        size: 0.1,
        price: 60000.,
        resting: "502",
    },
];

#[test]
#[ignore = "TEAL-1372: still waits behind the opening"]
fn every_way_out_passes_an_unanswered_opening() {
    let start = || (ready().inner, NOW + 1000.);
    let seen = getting_out(COINS, start, |r| {
        (r.method == Method::Get).then(|| r#"{"data":{"orders":[]}}"#.into())
    });
    assert_gets_out(&seen);
}
