//! TEAL-242: KuCoin Futures has no native amend, so a limit amend cancels and then
//! places a replacement. Just before the cancel it reads the contract's live
//! `buyLimit`/`sellLimit` and refuses, NotSent, a replacement past them.
use super::*;

fn capture() -> serde_json::Value {
    serde_json::from_str(include_str!("../fixtures/price-band.json")).unwrap()
}
/// The captured NEARUSDTM row, moved onto the harness's XBTUSDTM market and edges.
fn band_body(buy: f64, sell: f64) -> String {
    let fixture = capture();
    let mut body: serde_json::Value =
        serde_json::from_str(fixture["contract"]["response"]["body"].as_str().unwrap()).unwrap();
    body["data"]["symbol"] = "XBTUSDTM".into();
    body["data"]["buyLimit"] = buy.into();
    body["data"]["sellLimit"] = sell.into();
    body.to_string()
}
fn amend(h: &mut Harness, side: OrderSide, price: Option<f64>, amount: Option<f64>) {
    h.set_order("old", OrderType::Limit, 6.0);
    h.engine.store_mut().update_order("old", |o| o.side = side);
    h.command(Command::AmendOrder {
        command: 1,
        id: "old".into(),
        price,
        amount,
    });
    h.metadata(false, "CROSS");
}
/// Nothing was written and the order still rests unchanged.
fn refused(h: &Harness, order: &Order) -> safe_cex_engine::VenueError {
    assert!(h.done(1).is_err());
    let error = failure(h);
    assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
    assert!(writes(h).is_empty(), "{:?}", writes(h));
    assert!(!h.has("/api/v1/"), "nothing follows a refused band");
    assert_eq!(h.engine.store().order("old"), Some(order));
    error
}

#[test]
fn a_limit_amend_past_the_band_is_refused_before_its_cancel() {
    for (side, price, text) in [
        (
            OrderSide::Buy,
            105.2,
            "Your BTCUSDT order was not changed: a buy limit at 105.2 is past KuCoin's maximum buying price of 105",
        ),
        (
            OrderSide::Sell,
            94.9,
            "Your BTCUSDT order was not changed: a sell limit at 94.9 is past KuCoin's minimum selling price of 95",
        ),
    ] {
        let mut h = Harness::new();
        amend(&mut h, side, Some(price), None);
        let order = h.engine.store().order("old").unwrap().clone();
        h.band(200, &band_body(105.0, 95.0));
        assert_eq!(refused(&h, &order).message, text);
    }
}

#[test]
fn a_price_on_the_edge_or_far_from_the_band_is_cancelled_and_replaced() {
    // The band is one-sided: a buy is bounded above, a sell below (live 2026-12-03).
    for (side, price) in [
        (OrderSide::Buy, 105.0),
        (OrderSide::Buy, 50.0),
        (OrderSide::Sell, 95.0),
        (OrderSide::Sell, 200.0),
    ] {
        let mut h = Harness::new();
        amend(&mut h, side, Some(price), None);
        h.band(200, &band_body(105.0, 95.0));
        let cancel = h.take("/api/v1/orders/old");
        assert_eq!(cancel.method, Method::Delete);
        h.response(
            &cancel,
            200,
            r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
        );
        h.pace();
        h.confirm_cancel("old", 10.0, 4.0);
        let body = h.take("/api/v1/orders").body.unwrap();
        assert!(
            body.contains(&format!(
                r#""price":"{}""#,
                safe_cex_engine::num::format(price)
            )),
            "{body}"
        );
    }
}

#[test]
fn a_resize_is_checked_at_the_orders_own_price() {
    let mut h = Harness::new();
    amend(&mut h, OrderSide::Buy, None, Some(8.0));
    let order = h.engine.store().order("old").unwrap().clone();
    h.band(200, &band_body(99.9, 50.0));
    assert_eq!(
        refused(&h, &order).message,
        "Your BTCUSDT order was not changed: a buy limit at 100 is past KuCoin's maximum buying price of 99.9"
    );
}

#[test]
fn an_unreadable_band_refuses_the_amend() {
    let unreadable =
        "Your BTCUSDT order was not changed: KuCoin's price limits couldn't be read. Try again.";
    let missing = band_body(105.0, 95.0).replace(r#""buyLimit""#, r#""buyLimitGone""#);
    let other = band_body(105.0, 95.0).replace("XBTUSDTM", "ETHUSDTM");
    for (status, body) in [
        (200, r#"{"code":"400100","msg":"refused"}"#.to_owned()),
        (200, missing),
        (200, band_body(0.0, 95.0)),
        (200, other),
        (503, band_body(105.0, 95.0)),
        (200, "not json".to_owned()),
    ] {
        let mut h = Harness::new();
        amend(&mut h, OrderSide::Buy, Some(101.0), None);
        let order = h.engine.store().order("old").unwrap().clone();
        h.band(status, &body);
        assert_eq!(refused(&h, &order).message, unreadable, "{status} {body}");
    }
    let mut h = Harness::new();
    amend(&mut h, OrderSide::Buy, Some(101.0), None);
    let order = h.engine.store().order("old").unwrap().clone();
    let read = h.take("/api/v1/contracts/XBTUSDTM");
    h.event(Event::HttpFailed {
        request: read.id,
        error: "lost band response",
    });
    h.pace();
    assert_eq!(refused(&h, &order).message, unreadable);
}

#[test]
fn a_bracketed_limit_past_the_band_keeps_its_entry_and_legs() {
    let mut h = Harness::new();
    h.set_order("parent", OrderType::Limit, 6.0);
    h.set_order("parent__stop_loss", OrderType::StopLoss, 6.0);
    let mut position = short_position();
    position.side = PositionSide::Long;
    h.engine.store_mut().set_positions(vec![position]);
    h.engine.store_mut().update_order("parent__stop_loss", |o| {
        o.side = OrderSide::Sell;
        o.price = 90.0;
    });
    h.fresh_ticker(95.0);
    let orders = h.engine.store().orders().to_vec();
    h.command(Command::AmendOrder {
        command: 1,
        id: "parent".into(),
        price: Some(120.0),
        amount: None,
    });
    h.metadata(false, "CROSS");
    h.band(200, &band_body(105.0, 95.0));
    let error = failure(&h);
    assert_eq!(
        error.message,
        "Your BTCUSDT order was not changed: a buy limit at 120 is past KuCoin's maximum buying price of 105"
    );
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(writes(&h).is_empty(), "{:?}", writes(&h));
    assert_eq!(h.engine.store().orders(), &orders[..]);
}

#[test]
fn a_bracketed_limit_with_an_unreadable_band_is_not_cancelled() {
    let mut h = Harness::new();
    h.set_order("parent", OrderType::Limit, 6.0);
    h.set_order("parent__stop_loss", OrderType::StopLoss, 6.0);
    let mut position = short_position();
    position.side = PositionSide::Long;
    h.engine.store_mut().set_positions(vec![position]);
    h.engine.store_mut().update_order("parent__stop_loss", |o| {
        o.side = OrderSide::Sell;
        o.price = 90.0;
    });
    h.fresh_ticker(95.0);
    h.command(Command::AmendOrder {
        command: 1,
        id: "parent".into(),
        price: Some(101.0),
        amount: None,
    });
    h.metadata(false, "CROSS");
    let read = h.take("/api/v1/contracts/XBTUSDTM");
    h.event(Event::HttpFailed {
        request: read.id,
        error: "lost band response",
    });
    let error = failure(&h);
    assert_eq!(
        error.message,
        "Your BTCUSDT order was not changed: KuCoin's price limits couldn't be read. Try again."
    );
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(writes(&h).is_empty(), "{:?}", writes(&h));
}

#[test]
fn a_stop_amend_reads_no_band() {
    let mut h = Harness::new();
    resting_stop(&mut h);
    amend_stop(&mut h, "old", 120.0);
    h.metadata(false, "CROSS");
    assert!(!h.has("/api/v1/contracts/"));
    assert_eq!(h.take("/api/v1/orders/old").method, Method::Delete);
}

/// The band can move between the read and the replacement: live, `buyLimit` read
/// 3.611 and a buy at 3.612 was refused at 3.61. That refusal still says what happened.
#[test]
fn a_band_refusal_after_the_cancel_says_the_order_was_cancelled() {
    let fixture = capture();
    let response = &fixture["movedAfterRead"]["response"];
    let (text, error) = refused_amend_replacement(
        response["status"].as_u64().unwrap() as u16,
        response["body"].as_str().unwrap(),
    );
    assert!(
        text.contains("order was cancelled and its replacement was declined"),
        "{text}"
    );
    assert!(
        text.contains("Order price cannot be higher than 3.61."),
        "{text}"
    );
    assert_eq!(error.venue_code.as_deref(), Some("300011"));
    assert_ne!(error.outcome, Some(Outcome::Unknown));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn hosted_budget_bracket_band_preserves_typed_refusal_before_cancel() {
    let mut h = Harness::new();
    h.set_order("parent", OrderType::Limit, 6.0);
    h.set_order("parent__stop_loss", OrderType::StopLoss, 6.0);
    let mut position = short_position();
    position.side = PositionSide::Long;
    h.engine.store_mut().set_positions(vec![position]);
    h.engine.store_mut().update_order("parent__stop_loss", |o| {
        o.side = OrderSide::Sell;
        o.price = 90.;
    });
    h.fresh_ticker(95.);
    let original = h.engine.store().order("parent").unwrap().clone();
    h.command(Command::AmendOrder {
        command: 1,
        id: "parent".into(),
        price: Some(101.),
        amount: None,
    });
    h.metadata_replies(false, "CROSS");
    let index = h
        .actions
        .iter()
        .position(|a| matches!(a, Action::SetTimer { at_ms, .. } if *at_ms == h.now + 20.))
        .expect("preflight pacing timer");
    let Action::SetTimer { timer, at_ms } = h.actions.remove(index) else {
        unreachable!()
    };
    h.now = at_ms;
    h.engine.handle(h.now, Event::TimerFired { timer });
    h.engine.prepare_dispatch(h.now);
    let preparation = h
        .engine
        .drain_actions()
        .find_map(|a| match a {
            Action::ManagedHttp(a) => match *a {
                safe_cex_engine::request_context::HttpAction::Prepare {
                    preparation,
                    request,
                    ..
                } if request.url.contains("/api/v1/contracts/") => Some(preparation),
                _ => None,
            },
            _ => None,
        })
        .expect("managed band preparation");
    assert!(h.engine.http_request_write_owned(preparation));
    let message = "Allowance reached. Try again shortly.";
    h.engine.http_preparation_failed(
        h.now,
        preparation,
        safe_cex_engine::request_context::Error::Invalid,
        safe_cex_engine::VenueError::new(message)
            .kind(safe_cex_engine::ErrorKind::RateLimited)
            .outcome(Outcome::NotSent),
    );
    h.actions.extend(
        h.engine
            .drain_actions()
            .map(|action| plain(action, &mut h.failures)),
    );
    let error = failure(&h);
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::RateLimited));
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert_eq!(error.message, message);
    assert!(writes(&h).is_empty());
    assert_eq!(h.engine.store().order("parent"), Some(&original));
}
