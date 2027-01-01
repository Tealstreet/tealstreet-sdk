//! What waits behind an opening order that is never answered (TEAL-1372).
#[allow(dead_code)]
mod support;
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out};

use safe_cex_engine::Method;
const COINS: [Held<'static>; 2] = [
    Held {
        symbol: "BTCUSDT",
        size: 60.,
        price: 59000.,
        resting: "501",
    },
    Held {
        symbol: "ETHUSDT",
        size: 60.,
        price: 59000.,
        resting: "502",
    },
];
/// Every read has landed, each coin's setting included; `TestEngine` only wraps the engine.
fn ready() -> support::TestEngine {
    let (mut e, _, reads, _) = support::private_started();
    for r in reads {
        support::response(&mut e, &r, r#"{"success":true,"code":0,"data":[]}"#);
    }
    e
}
#[test]
#[ignore = "TEAL-1372: still waits behind the opening"]
fn every_way_out_passes_an_unanswered_opening() {
    let seen = getting_out(
        COINS,
        || (ready().into_engine(), 1_000.),
        |r| {
            let setting = r.url.contains("/position/leverage?");
            let empty = r#"{"success":true,"code":0,"data":[]}"#;
            (r.method == Method::Get).then(|| if setting { support::SETTING } else { empty }.into())
        },
    );
    assert_gets_out(&seen);
}
