//! What waits behind an opening order that is never answered (TEAL-1372).
#[allow(dead_code)]
mod support;
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out};

use safe_cex_engine::Method;
const COINS: [Held<'static>; 2] = [
    Held {
        symbol: "BTCUSDT",
        size: 4.,
        price: 60000.,
        resting: "501",
    },
    Held {
        symbol: "ETHUSDT",
        size: 4.,
        price: 60000.,
        resting: "502",
    },
];
fn resting(id: &str, inst: &str) -> String {
    format!(
        r#"{{"orderId":"{id}","instId":"{inst}","marginMode":"cross","positionSide":"net","side":"buy","orderType":"limit","price":"60000","size":"4","filledSize":"0","state":"live","reduceOnly":"false","orderCategory":"normal","leverage":"10"}}"#
    )
}
fn ready() -> support::Harness {
    let mut h = support::Harness::new();
    h.open_private();
    h.reply(
        "margin-mode",
        r#"{"code":"0","data":{"marginMode":"cross"}}"#,
    );
    h.reply(
        "position-mode",
        r#"{"code":"0","data":{"positionMode":"net_mode"}}"#,
    );
    h.reply(
        "account/positions",
        &format!(r#"{{"code":"0","data":[{}]}}"#, support::POSITION),
    );
    h.reply("balances", r#"{"code":"0","data":[{"currency":"USDT","balance":"1010","available":"1000","frozen":"10"}]}"#);
    h.reply(
        "orders-pending",
        &format!(
            r#"{{"code":"0","data":[{},{}]}}"#,
            resting("501", "BTC-USDT"),
            resting("502", "ETH-USDT")
        ),
    );
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    h
}
#[test]
#[ignore = "TEAL-1372: still waits behind the opening"]
fn every_way_out_passes_an_unanswered_opening() {
    let seen = getting_out(
        COINS,
        || {
            let h = ready();
            (h.e, h.now)
        },
        |r| (r.method == Method::Get).then(|| r#"{"code":"0","data":[]}"#.into()),
    );
    assert_gets_out(&seen);
}
