//! TEALSTREET-NEXT-ESS: an unconfirmed setting names the setting, not open orders.
mod support;
use safe_cex_engine::{Command, Event, Outcome, SETTING_GUIDANCE};
use support::{Harness, Options};

fn ready() -> Harness {
    let mut h = Harness::started(Options {
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    h.respond("/fapi/v1/exchangeInfo", 200, support::EXCHANGE_INFO);
    h.respond(
        "/fapi/v1/leverageBracket",
        200,
        r#"[{"symbol":"BTCUSDT","brackets":[{"bracket":1,"initialLeverage":125,"notionalCap":50000}]}]"#,
    );
    h.respond("/fapi/v1/ticker/24hr", 200, support::DAILY);
    h.respond("/fapi/v1/ticker/bookTicker", 200, support::BOOK_TICKERS);
    h.respond("/fapi/v1/premiumIndex", 200, support::PREMIUM);
    h.requests.clear();
    h
}

fn assert_setting_guidance(h: &Harness, command: u32) {
    let failure = &h.failures.iter().find(|(id, _)| *id == command).unwrap().1;
    assert_eq!(failure.outcome, Some(Outcome::Unknown));
    assert!(
        failure.message.ends_with(SETTING_GUIDANCE),
        "{}",
        failure.message
    );
    assert!(
        !failure.message.contains("open orders"),
        "{}",
        failure.message
    );
}

#[test]
fn a_timed_out_leverage_change_names_the_setting() {
    let mut h = ready();
    h.event(Event::Command(Command::SetLeverage {
        command: 90,
        symbol: "BTCUSDT".into(),
        leverage: 5.,
        side: None,
    }));
    let request = h.take("/fapi/v1/leverage");
    h.event(Event::HttpFailed {
        request: request.id,
        error: "Request timed out",
    });
    assert_setting_guidance(&h, 90);
}

#[test]
fn an_unconfirmed_margin_type_change_names_the_setting() {
    let mut h = ready();
    h.event(Event::Command(Command::SetMarginType {
        command: 91,
        symbol: "BTCUSDT".into(),
        isolated: true,
    }));
    let request = h.take("/fapi/v1/marginType");
    h.reply(
        request.id,
        503,
        "",
        r#"{"code":-1001,"msg":"Internal error; unable to process your request. Please try again."}"#,
    );
    assert_setting_guidance(&h, 91);
}
