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

#[test]
fn an_unconfirmed_position_mode_change_names_the_setting() {
    let mut h = ready();
    h.event(Event::Command(Command::SetPositionMode {
        command: 93,
        hedged: true,
        symbol: None,
    }));
    let request = h.take("/fapi/v1/positionSide/dual");
    h.event(Event::HttpFailed {
        request: request.id,
        error: "Request timed out",
    });
    assert_setting_guidance(&h, 93);
}

#[test]
fn an_order_reusing_a_settings_id_keeps_the_order_guidance() {
    use safe_cex_engine::model::{OrderSide, OrderType, PlaceOrderOpts};
    let mut h = ready();
    h.event(Event::Command(Command::SetLeverage {
        command: 92,
        symbol: "BTCUSDT".into(),
        leverage: 5.,
        side: None,
    }));
    let request = h.take("/fapi/v1/leverage");
    h.event(Event::HttpFailed {
        request: request.id,
        error: "Request timed out",
    });
    assert_setting_guidance(&h, 92);
    h.failures.clear();
    h.event(Event::Command(Command::PlaceOrders {
        command: 92,
        orders: vec![PlaceOrderOpts {
            symbol: "BTCUSDT".into(),
            kind: OrderType::Limit,
            side: OrderSide::Buy,
            amount: 0.001,
            price: Some(1000.),
            trigger_price: None,
            stop_loss: None,
            take_profit: None,
            reduce_only: None,
            time_in_force: None,
            trigger_type: None,
            tp_trigger_type: None,
            sl_trigger_type: None,
            client_order_id: None,
            max_slippage_pct: None,
            bybit_bbo: None,
            bybit_slippage_tolerance_ticks: None,
            implied_volatility: None,
            close: None,
            stp_mode: None,
            attached_stop_scope: None,
            replaces_order_id: None,
        }],
    }));
    let order = h.take("/fapi/v1/order");
    h.event(Event::HttpFailed {
        request: order.id,
        error: "Request timed out",
    });
    let failure = &h.failures.iter().find(|(id, _)| *id == 92).unwrap().1;
    assert_eq!(failure.outcome, Some(Outcome::Unknown));
    assert!(
        !failure.message.contains(SETTING_GUIDANCE),
        "{}",
        failure.message
    );
    assert!(
        failure.message.contains("open orders"),
        "{}",
        failure.message
    );
}
