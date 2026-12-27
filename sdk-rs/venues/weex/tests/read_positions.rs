//! `readPositions` answers only from a full positions list asked for after the command.
#[macro_use]
#[path = "../../../engine/tests/support/fresh_positions.rs"]
mod fresh_positions;
use fresh_positions::Fixture;

mod support;
use safe_cex_engine::Engine;
use safe_cex_venue_weex::WeexFutures;
use support::setup::Options;

fn engine() -> Engine<WeexFutures> {
    support::setup::engine(Options {
        key: Some("key".into()),
        secret: Some("secret".into()),
        passphrase: Some("passphrase".into()),
        private_ws_headers: true,
        ..Options::default()
    })
}
fn reply(url: &str) -> (&'static str, String) {
    let body = if url.contains("exchangeInfo") {
        r#"{"symbols":[{"symbol":"BTCUSDT","baseAsset":"BTC","quoteAsset":"USDT","marginAsset":"USDT","pricePrecision":1,"quantityPrecision":6,"contractVal":0.000001,"minOrderSize":0.0001,"maxOrderSize":10000,"maxLeverage":408}]}"#
    } else if url.contains("24hr") {
        r#"[{"symbol":"BTCUSDT","lastPrice":"90000"}]"#
    } else if url.contains("bookTicker") {
        r#"[{"symbol":"BTCUSDT","bidPrice":"89999","askPrice":"90001"}]"#
    } else if url.contains("accountConfig") {
        r#"{"dualSidePosition":true,"canTrade":true}"#
    } else if url.contains("symbolConfig") {
        r#"[{"symbol":"BTCUSDT","marginType":"CROSSED","separatedType":"COMBINED","crossLeverage":"20","isolatedLongLeverage":"10","isolatedShortLeverage":"15"}]"#
    } else {
        "[]"
    };
    ("", body.into())
}
fn fixture() -> Fixture {
    Fixture {
        now: 1_773_295_700_000.0,
        path: "allPosition",
        list: |rows| format!("[{rows}]"),
        row: r#"{"id":1,"symbol":"BTCUSDT","side":"LONG","marginType":"CROSSED","separatedMode":"COMBINED","leverage":"100","size":"0.02","openValue":"1801","updatedTime":1773295700000}"#,
        size: 0.02,
        symbol: "BTCUSDT",
        zero: r#"{"id":1,"symbol":"BTCUSDT","side":"LONG","marginType":"CROSSED","separatedMode":"COMBINED","leverage":"100","size":"0","openValue":"0","updatedTime":1773295700000}"#,
        other_side: Some(
            r#"{"id":2,"symbol":"BTCUSDT","side":"SHORT","marginType":"CROSSED","separatedMode":"COMBINED","leverage":"100","size":"0.01","openValue":"900","updatedTime":1773295700000}"#,
        ),
        malformed: r#"{"id":1,"symbol":"BTCUSDT","side":"LONG","size":{}}"#,
        unlisted: r#"{"id":3,"symbol":"DOGEUSDT","side":"LONG","marginType":"CROSSED","separatedMode":"COMBINED","leverage":"10","size":"5","openValue":"1","updatedTime":1773295700000}"#,
        // The store keeps this venue's positions whatever the catalogue lists.
        unlisted_answer: r#"{"skipped":[],"open":[{"symbol":"DOGEUSDT","side":"long","contracts":5.0}]}"#,
        stream: r#"{"e":"positions","d":[{"symbol":"BTCUSDT","side":"LONG","size":"0.03","openValue":"2700","updatedTime":"1773295701000"}]}"#,
        streamed: 0.03,
        welcome: &[],
        reply,
    }
}
fresh_positions_cases!(engine(), fixture());
