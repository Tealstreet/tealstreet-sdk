//! What waits behind an opening order that is never answered (TEAL-1372).
#[allow(dead_code)]
mod support;
use safe_cex_engine::test_support::{Held, assert_gets_out, getting_out};

use safe_cex_engine::{Event, Method};
use safe_cex_venue_binance::Variant;
use support::{Harness, keyed};
const COINS: [Held<'static>; 2] = [
    Held {
        symbol: "BTCUSDT",
        size: 0.01,
        price: 95000.,
        resting: "501",
    },
    Held {
        symbol: "ETHUSDT",
        size: 0.01,
        price: 95000.,
        resting: "502",
    },
];
fn ready() -> Harness {
    let mut h = Harness::started(keyed(Variant::UsdM, "test-key", "test-seed"));
    h.respond("/fapi/v1/exchangeInfo", 200, support::EXCHANGE_INFO);
    h.respond("/fapi/v1/leverageBracket", 200, "[]");
    h.respond("/fapi/v1/ticker/24hr", 200, support::DAILY);
    h.respond("/fapi/v1/ticker/bookTicker", 200, support::BOOK_TICKERS);
    h.respond("/fapi/v1/premiumIndex", 200, support::PREMIUM);
    h.respond("/fapi/v1/listenKey", 200, r#"{"listenKey":"private-key"}"#);
    h.respond(
        "/fapi/v1/positionSide/dual",
        200,
        r#"{"dualSidePosition":false}"#,
    );
    h.respond("/fapi/v3/positionRisk", 200, "[]");
    h.respond("/fapi/v1/symbolConfig", 200, "[]");
    h.respond("/fapi/v3/account", 200, r#"{"assets":[]}"#);
    h.respond("/fapi/v1/openOrders", 200, "[]");
    h.respond("/fapi/v1/openAlgoOrders", 200, "[]");
    let socket = h.socket("/private/ws").unwrap();
    h.event(Event::WsOpened { socket });
    h.answer_open_reads();
    h
}
#[test]
fn every_way_out_passes_an_unanswered_opening() {
    let seen = getting_out(
        COINS,
        || {
            let h = ready();
            (h.engine, h.now)
        },
        |r| (r.method == Method::Get).then(|| "[]".into()),
    );
    assert_gets_out(&seen);
}
