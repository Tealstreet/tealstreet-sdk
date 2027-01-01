//! What waits behind an opening order that is never answered (TEAL-1372).
#[allow(dead_code)]
mod support;
use safe_cex_engine::Method;
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out};
const COINS: [Held<'static>; 2] = [
    Held {
        symbol: "BTCUSDC",
        size: 1.,
        price: 50000.,
        resting: "501",
    },
    Held {
        symbol: "ETHUSDC",
        size: 1.,
        price: 2100.,
        resting: "502",
    },
];

#[test]
#[ignore = "TEAL-1372: still waits behind the opening"]
fn every_way_out_passes_an_unanswered_opening() {
    let ready = || (support::ready().0, 1000.);
    let seen = getting_out(COINS, ready, |r| {
        let body = || support::account_body(&r.url, support::ORDER, "[]", support::POSITIONS);
        (r.method == Method::Get).then(body)
    });
    assert_gets_out(&seen);
}
