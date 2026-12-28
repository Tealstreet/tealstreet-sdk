//! `readPositions` answers only from a full positions list asked for after the command.
#[macro_use]
#[path = "../../../engine/tests/support/fresh_positions.rs"]
mod fresh_positions;
use fresh_positions::Fixture;

mod support;
use safe_cex_engine::Engine;
use safe_cex_venue_mexc::MexcFutures;

fn engine() -> Engine<MexcFutures> {
    support::configured(support::Options {
        recv_window: None,
        read_credentials: None,
        public_data_only: false,
        key: Some("replay-key".into()),
        secret: Some("replay-secret".into()),
    })
    .into_engine()
}
fn reply(url: &str) -> (&'static str, String) {
    let body = if url.contains("contract/detail") {
        support::MARKETS
    } else if url.contains("contract/ticker") {
        support::TICKERS
    } else if url.contains("position_mode") {
        r#"{"success":true,"code":0,"data":1}"#
    } else {
        r#"{"success":true,"code":0,"data":[]}"#
    };
    ("", body.into())
}
fn fixture() -> Fixture {
    Fixture {
        now: 1_700_000_000_000.0,
        path: "open_positions",
        list: |rows| format!(r#"{{"success":true,"code":0,"data":[{rows}]}}"#),
        row: r#"{"positionId":1,"symbol":"BTC_USDT","positionType":1,"holdVol":60,"holdAvgPrice":60000,"leverage":10,"openType":1,"positionMode":1,"unrealized":6,"liquidatePrice":50000,"im":36,"updateTime":1700000000000}"#,
        size: 0.006,
        symbol: "BTCUSDT",
        zero: r#"{"positionId":1,"symbol":"BTC_USDT","positionType":1,"holdVol":0,"holdAvgPrice":0,"leverage":10,"openType":1,"positionMode":1,"updateTime":1700000000000}"#,
        other_side: Some(
            r#"{"positionId":2,"symbol":"BTC_USDT","positionType":2,"holdVol":30,"holdAvgPrice":60000,"leverage":10,"openType":1,"positionMode":1,"unrealized":0,"liquidatePrice":70000,"im":18,"updateTime":1700000000000}"#,
        ),
        malformed: r#"{"positionId":1,"symbol":"BTC_USDT","positionType":1,"holdVol":{}}"#,
        unlisted: r#"{"positionId":3,"symbol":"DOGE_USDT","positionType":1,"holdVol":5,"holdAvgPrice":1,"leverage":10,"openType":1,"positionMode":1,"updateTime":1700000000000}"#,
        unlisted_answer: r#"{"skipped":["DOGEUSDT"],"open":[]}"#,
        stream: r#"{"channel":"push.personal.position","data":{"positionId":1,"symbol":"BTC_USDT","positionType":1,"holdVol":90,"holdAvgPrice":60000,"leverage":10,"openType":1,"positionMode":1,"unrealized":6,"liquidatePrice":50000,"im":36,"updateTime":1700000001000}}"#,
        streamed: 0.009,
        welcome: &[r#"{"channel":"rs.login","data":"success"}"#],
        reply,
    }
}
fresh_positions_cases!(engine(), fixture());
