//! `readPositions` answers only from a full positions list asked for after the command.
#[macro_use]
#[path = "../../../engine/tests/support/fresh_positions.rs"]
mod fresh_positions;
use fresh_positions::Fixture;

#[allow(dead_code)]
mod support;
use safe_cex_engine::Engine;
use safe_cex_venue_backpack::{Backpack, Options};

fn engine() -> Engine<Backpack> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    support::configured_account(Options {
        identity: None,
        read_identity: None,
        read_credentials_status: None,
        read_credentials: None,
        public_data_only: false,
        key: Some("test-public-key".into()),
        // Public deterministic test seed; never a real exchange account.
        secret: Some(STANDARD.encode([7u8; 32])),
        recv_window: None,
    })
}
fn reply(url: &str) -> (&'static str, String) {
    let body = if url.ends_with("/markets") {
        support::MARKETS
    } else if url.ends_with("/account") {
        r#"{"leverageLimit":"10"}"#
    } else if url.ends_with("/collateral") {
        support::BALANCE
    } else {
        "[]"
    };
    ("", body.into())
}
fn fixture() -> Fixture {
    Fixture {
        now: 1_000.0,
        path: "/api/v1/position",
        list: |rows| format!("[{rows}]"),
        row: r#"{"symbol":"SOL_USDC_PERP","netQuantity":"5","entryPrice":"140","netExposureNotional":"705","pnlUnrealized":"5","estLiquidationPrice":"100"}"#,
        size: 5.0,
        symbol: support::SYMBOL,
        zero: r#"{"symbol":"SOL_USDC_PERP","netQuantity":"0","entryPrice":"0","netExposureNotional":"0","pnlUnrealized":"0","estLiquidationPrice":"0"}"#,
        other_side: None,
        malformed: r#"{"symbol":"SOL_USDC_PERP","netQuantity":{}}"#,
        unlisted: r#"{"symbol":"DOGE_USDC_PERP","netQuantity":"5","entryPrice":"1","netExposureNotional":"5","pnlUnrealized":"0","estLiquidationPrice":"0"}"#,
        unlisted_answer: r#"{"skipped":["DOGE_USDC_PERP"],"open":[]}"#,
        stream: r#"{"stream":"account.positionUpdate","data":{"e":"positionOpened","E":5000000,"s":"SOL_USDC_PERP","q":"3","n":"420","B":"140","l":"100","f":"0.1","P":"0"}}"#,
        streamed: 3.0,
        welcome: &[],
        reply,
    }
}
fresh_positions_cases!(engine(), fixture());
