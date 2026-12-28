//! `readPositions` answers only from a full positions list asked for after the command.
#[macro_use]
#[path = "../../../engine/tests/support/fresh_positions.rs"]
mod fresh_positions;
use fresh_positions::Fixture;

mod support;
use safe_cex_engine::Engine;
use safe_cex_venue_kucoin::Kucoin;
use support::credentials::Options;

fn engine() -> Engine<Kucoin> {
    support::credentials::engine(
        Options {
            key: Some("key".into()),
            secret: Some("secret".into()),
            passphrase: Some("passphrase".into()),
            ..Default::default()
        },
        Kucoin::new,
    )
}
fn reply(url: &str) -> (&'static str, String) {
    let body = if url.contains("/contracts/active") {
        r#"{"code":"200000","data":[{"symbol":"XBTUSDTM","baseCurrency":"XBT","quoteCurrency":"USDT","settleCurrency":"USDT","status":"Open","lotSize":1,"tickSize":0.1,"multiplier":0.001,"maxOrderQty":100000,"maxLeverage":100}]}"#
    } else if url.contains("/allTickers") {
        r#"{"code":"200000","data":[{"symbol":"XBTUSDTM","price":"100","bestBidPrice":"99","bestAskPrice":"101"}]}"#
    } else if url.contains("/bullet-private") {
        r#"{"code":"200000","data":{"token":"private-token","instanceServers":[{"endpoint":"wss://example.test/private","pingInterval":18000,"pingTimeout":10000}]}}"#
    } else if url.contains("/account-overview") {
        r#"{"code":"200000","data":{"availableBalance":"950","orderMargin":"50","accountEquity":"1010","unrealisedPNL":"10"}}"#
    } else if url.contains("/getPositionMode") {
        r#"{"code":"200000","data":{"positionMode":1}}"#
    } else if url.contains("rders?") {
        r#"{"code":"200000","data":{"currentPage":1,"totalPage":1,"totalNum":0,"items":[]}}"#
    } else {
        r#"{"code":"200000","data":[]}"#
    };
    ("", body.into())
}
fn fixture() -> Fixture {
    Fixture {
        now: 1_610_000_000_000.0,
        path: "/api/v1/positions",
        list: |rows| format!(r#"{{"code":"200000","data":[{rows}]}}"#),
        row: r#"{"symbol":"XBTUSDTM","currentQty":10,"avgEntryPrice":"90","markPrice":"100","leverage":"10","marginMode":"CROSS","positionSide":"LONG","positionMode":1,"currentTimestamp":1610000001000}"#,
        size: 0.01,
        symbol: "BTCUSDT",
        zero: r#"{"symbol":"XBTUSDTM","currentQty":0,"leverage":"10","marginMode":"CROSS","positionSide":"LONG","positionMode":1,"currentTimestamp":1610000003000}"#,
        other_side: Some(
            r#"{"symbol":"XBTUSDTM","currentQty":-5,"avgEntryPrice":"90","markPrice":"100","leverage":"10","marginMode":"CROSS","positionSide":"SHORT","positionMode":1,"currentTimestamp":1610000004000}"#,
        ),
        malformed: r#"{"symbol":"XBTUSDTM","currentQty":{}}"#,
        unlisted: r#"{"symbol":"DOGEUSDTM","currentQty":5,"leverage":"10","marginMode":"CROSS","positionSide":"LONG","positionMode":1,"currentTimestamp":1610000001000}"#,
        unlisted_answer: r#"{"skipped":["DOGEUSDT"],"open":[]}"#,
        stream: r#"{"type":"message","topic":"/contract/positionAll","data":{"symbol":"XBTUSDTM","currentQty":30,"avgEntryPrice":"90","markPrice":"100","leverage":"10","marginMode":"CROSS","positionSide":"LONG","positionMode":1,"currentTimestamp":1610000002000}}"#,
        streamed: 0.03,
        welcome: &[r#"{"type":"welcome"}"#],
        reply,
    }
}
fresh_positions_cases!(engine(), fixture());
