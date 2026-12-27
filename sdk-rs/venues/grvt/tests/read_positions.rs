//! `readPositions` answers only from a full positions list asked for after the command.
#[macro_use]
#[path = "../../../engine/tests/support/fresh_positions.rs"]
mod fresh_positions;
use fresh_positions::Fixture;

use safe_cex_engine::Engine;
use safe_cex_venue_grvt::{Grvt, Options};

fn engine() -> Engine<Grvt> {
    safe_cex_engine::test_support::seeded_engine(Grvt::new(Options {
        key: Some("fixture-api-key".into()),
        secret: Some(format!("0x{}", "01".repeat(32))),
        ..Options::default()
    }))
}
fn reply(url: &str) -> (&'static str, String) {
    if url.ends_with("login") {
        return (
            "x-ts-grvt-session: fixture-session\nx-grvt-account-id: 0xaccount",
            r#"{"status":"success"}"#.into(),
        );
    }
    let body = if url.ends_with("all_instruments") {
        r#"{"r":[{"i":"BTC_USDT_Perp","ih":"0x030501","b":"BTC","q":"USDT","k":"PERPETUAL","ts":"0.1","ms":"0.001","mp":"1000","bd":9,"qd":6}]}"#
    } else if url.ends_with("aggregated_account_summary") {
        r#"{"r":{"te":"100","ts2":"80","tu":"2","sas":[{"si":"777"}]}}"#
    } else if url.ends_with("get_all_initial_leverage") {
        r#"{"r":[{"i":"BTC_USDT_Perp","l":"20","ml":"1","ml1":"50"}]}"#
    } else if url.ends_with("get_authorized_builders") {
        r#"{"results":[]}"#
    } else {
        r#"{"r":[]}"#
    };
    ("", body.into())
}
fn fixture() -> Fixture {
    Fixture {
        now: 1_700_000_000_000.0,
        path: "/lite/v1/positions",
        list: |rows| format!(r#"{{"r":[{rows}]}}"#),
        row: r#"{"i":"BTC_USDT_Perp","s":"2","ep":"100","n":"200","l":"20","el":"50","up":"0","mt":"CROSS","et":"1700000000900000000"}"#,
        size: 2.0,
        symbol: "BTC_USDT_PERP",
        zero: r#"{"i":"BTC_USDT_Perp","s":"0","ep":"0","n":"0","l":"20","el":"0","up":"0","mt":"CROSS","et":"1700000000900000000"}"#,
        other_side: None,
        malformed: r#"{"i":"BTC_USDT_Perp","s":{}}"#,
        unlisted: r#"{"i":"DOGE_USDT_Perp","s":"5","ep":"1","n":"5","l":"20","el":"0","up":"0","mt":"CROSS","et":"1700000000900000000"}"#,
        unlisted_answer: r#"{"skipped":["DOGE_USDT_Perp"],"open":[]}"#,
        stream: r#"{"s":"v1.position","f":{"i":"BTC_USDT_Perp","s":"3","ep":"100","n":"300","l":"20","el":"50","up":"0","mt":"CROSS","et":"1700000001000000000"}}"#,
        streamed: 3.0,
        welcome: &[r#"{"type":"auth_success"}"#],
        reply,
    }
}
fresh_positions_cases!(engine(), fixture());
