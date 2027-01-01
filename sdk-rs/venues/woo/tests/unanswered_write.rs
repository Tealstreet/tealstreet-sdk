//! What waits behind an opening order that is never answered (TEAL-1372).
#[allow(dead_code)]
mod support;
use safe_cex_engine::Method;
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out, seeded_engine};
use safe_cex_venue_woo::{Options, Woo};
const COINS: [Held<'static>; 2] = [
    Held {
        symbol: "BTCUSDT",
        size: 0.01,
        price: 59000.,
        resting: "501",
    },
    Held {
        symbol: "ETHUSDT",
        size: 0.01,
        price: 59000.,
        resting: "502",
    },
];

fn ready() -> (support::TestEngine, f64) {
    let (seed, _) = support::started();
    let mut engine = seeded_engine(Woo::new(Options {
        key: Some("fixture-key".into()),
        secret: Some("fixture-secret".into()),
        application_id: Some("fixture-app".into()),
        ..Default::default()
    }));
    let store = engine.store_mut();
    store.set_markets(seed.store().markets().to_vec());
    store.set_tickers(seed.store().tickers().to_vec());
    (engine, 1000.)
}

#[test]
#[ignore = "TEAL-1372: still waits behind the opening"]
fn every_way_out_passes_an_unanswered_opening() {
    let seen = getting_out(COINS, ready, |r| {
        (r.method == Method::Get).then(|| r#"{"success":true,"data":{"rows":[]},"rows":[]}"#.into())
    });
    assert_gets_out(&seen);
}
