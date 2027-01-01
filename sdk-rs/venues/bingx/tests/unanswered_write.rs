//! What waits behind an opening order that is never answered (TEAL-1372).
#[allow(dead_code)]
mod support;
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out};

use safe_cex_engine::Method;
use safe_cex_engine::model::*;
const COINS: [Held<'static>; 2] = [
    Held {
        symbol: "BTCUSDT",
        size: 1.,
        price: 100.,
        resting: "501",
    },
    Held {
        symbol: "ETHUSDT",
        size: 1.,
        price: 100.,
        resting: "502",
    },
];
const NOW: f64 = 1_700_000_000_000.;
fn market() -> Market {
    let range = |min, max| MinMax { min, max };
    Market {
        id: "BTC-USDT".into(),
        symbol: "BTCUSDT".into(),
        pretty_symbol: None,
        base: "BTC".into(),
        quote: "USDT".into(),
        active: true,
        precision: Precision {
            price: 0.1,
            amount: 0.001,
        },
        limits: Limits {
            amount: range(0.001, 2.),
            leverage: range(1., 125.),
            price: None,
        },
        contract_size: None,
        is_expiring: None,
        is_inverse: None,
        is_spot: None,
        is_perpetual: Some(true),
        is_read_only: None,
        isolated_only: None,
        reduce_only_market: false,
        taker_fee: None,
        maker_fee: None,
    }
}
#[test]
fn every_way_out_passes_an_unanswered_opening() {
    let seen = getting_out(
        COINS,
        || {
            let mut e = support::engine(support::Options {
                key: Some("k".into()),
                secret: Some("s".into()),
                ..Default::default()
            });
            e.store_mut().set_markets(vec![market()]);
            support::read_one_way(&mut e, NOW);
            (e, NOW)
        },
        |r| {
            let mode = r.url.contains("/positionSide/dual");
            (r.method == Method::Get).then(|| {
                if mode {
                    r#"{"code":0,"msg":"","data":{"dualSidePosition":"false"}}"#
                } else {
                    r#"{"code":0,"msg":"","data":{}}"#
                }
                .into()
            })
        },
    );
    assert_gets_out(&seen);
}
