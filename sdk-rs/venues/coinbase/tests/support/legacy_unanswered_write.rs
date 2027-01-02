//! What waits behind an opening order that is never answered (TEAL-1372).
use super::Session;
use safe_cex_engine::Method;
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out};
const COINS: [Held<'static>; 2] = [
    Held {
        symbol: "BTC-USD",
        size: 1.,
        price: 100.,
        resting: "501",
    },
    Held {
        symbol: "ETH-USD",
        size: 1.,
        price: 100.,
        resting: "502",
    },
];

#[test]
#[ignore = "TEAL-1372: still waits behind the opening"]
fn every_way_out_passes_an_unanswered_opening() {
    let ready = || {
        let s = Session::new("DEFAULT", true).ready();
        (s.e, s.now)
    };
    let seen = getting_out(COINS, ready, |r| {
        (r.method == Method::Get).then(|| r#"{"orders":[],"has_next":false}"#.into())
    });
    assert_gets_out(&seen);
}
