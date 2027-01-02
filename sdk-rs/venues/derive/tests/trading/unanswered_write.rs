//! What waits behind an opening order that is never answered (TEAL-1372).
use super::{Harness, NOW};
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out};
const COINS: [Held<'static>; 2] = [
    Held {
        symbol: "ETHUSDC",
        size: 0.5,
        price: 3000.,
        resting: "o-501",
    },
    Held {
        symbol: "BTCUSDC",
        size: 0.5,
        price: 3000.,
        resting: "o-502",
    },
];

#[test]
#[ignore = "TEAL-1372: still waits behind the opening"]
fn every_way_out_passes_an_unanswered_opening() {
    let ready = || (Harness::new().e, NOW + 1000.);
    let seen = getting_out(COINS, ready, |r| {
        let read = r.url.contains("/get_") || r.url.contains("/public/");
        read.then(|| r#"{"result":{"subaccount_id":9,"orders":[],"positions":[]}}"#.into())
    });
    assert_gets_out(&seen);
}
