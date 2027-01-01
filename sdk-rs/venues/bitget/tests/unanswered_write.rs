//! What waits behind an opening order that is never answered (TEAL-1372).
#[allow(dead_code)]
mod support;
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out};

use safe_cex_engine::Method;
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
#[test]
#[ignore = "TEAL-1372: still waits behind the opening"]
fn every_way_out_passes_an_unanswered_opening() {
    let seen = getting_out(
        COINS,
        || {
            let h = support::Harness::classic();
            (h.engine, h.now)
        },
        |r| {
            if r.method != Method::Get {
                return None;
            }
            let coin = COINS
                .iter()
                .find(|coin| r.url.contains(&format!("symbol={}", coin.symbol)));
            Some(match coin {
                Some(coin) if r.url.contains("/mix/account/account") => format!(
                    r#"{{"code":"00000","data":{{"symbol":"{}","marginMode":"crossed","posMode":"one_way_mode"}}}}"#,
                    coin.symbol
                ),
                _ => r#"{"code":"00000","data":{"entrustedList":[]}}"#.into(),
            })
        },
    );
    assert_gets_out(&seen);
}
