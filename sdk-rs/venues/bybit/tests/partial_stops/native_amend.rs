//! A stop or take profit is moved and resized in place, and never cancelled for it
//! (TEAL-312, TEAL-1562).
use super::*;

fn native_drag() -> (Harness, Profile) {
    let profile = PROFILES[0];
    let mut h = ready(profile);
    seed(
        &mut h,
        profile,
        "Sell",
        "StopLoss",
        "LastPrice",
        false,
        true,
    );
    h.command(Command::AmendOrder {
        command: 91,
        id: "partial".into(),
        price: Some(95.),
        amount: None,
    });
    (h, profile)
}

fn half_tick_stop() -> (Harness, Profile) {
    let profile = PROFILES[0];
    let mut h = ready(profile);
    seed(
        &mut h,
        profile,
        "Sell",
        "StopLoss",
        "LastPrice",
        false,
        true,
    );
    h.engine
        .store_mut()
        .update_markets(|market| market.precision.price = 0.5);
    (h, profile)
}

#[test]
fn native_partial_rounded_noop_keeps_protection_and_succeeds() {
    let (mut h, profile) = half_tick_stop();
    h.command(Command::AmendOrder {
        command: 91,
        id: "partial".into(),
        price: Some(90.1),
        amount: None,
    });
    let request = h.take("/v5/order/amend");
    assert!(body(&request).contains(r#""triggerPrice":"90""#));
    h.reply(
        request.id,
        200,
        r#"{"retCode":10001,"retMsg":"order not modified","result":{},"retExtInfo":{}}"#,
    );
    assert!(matches!(h.result(91), Some(Ok(_))));
    assert!(!h.has_request(profile.cancel_path()));
    assert!(!h.has_request("/v5/position/trading-stop"));
}

#[test]
fn native_partial_invalid_rounded_trigger_is_refused_before_any_write() {
    for (price, last) in [(0.1, 100.0), (95.3, 95.4)] {
        let (mut h, profile) = half_tick_stop();
        set_reference_prices(&mut h, 100.0, last);
        h.command(Command::AmendOrder {
            command: 91,
            id: "partial".into(),
            price: Some(price),
            amount: None,
        });
        assert!(matches!(h.result(91), Some(Err(_))));
        assert!(!h.has_request("/v5/order/amend"));
        assert!(!h.has_request(profile.cancel_path()));
        assert!(!h.has_request("/v5/position/trading-stop"));
    }
}

#[test]
fn native_partial_stop_amend_acceptance_keeps_the_original_order_until_census() {
    let (mut h, profile) = native_drag();
    assert!(!h.has_request(profile.cancel_path()));
    let request = h.take("/v5/order/amend");
    assert_eq!(
        body(&request),
        r#"{"category":"linear","symbol":"BTCUSDT","orderId":"partial","triggerPrice":"95"}"#
    );
    h.reply(request.id, 200, r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"partial","orderLinkId":""},"retExtInfo":{}}"#);
    assert!(!h.has_request(profile.cancel_path()));
    assert!(!h.has_request("/v5/position/trading-stop"));
    assert_eq!(h.engine.store().order("partial").unwrap().price, 90.);
    assert!(
        h.done
            .iter()
            .any(|(id, result)| *id == 91 && result.is_ok()),
        "{:?}",
        h.logs
    );
}

#[test]
fn native_partial_stop_price_refusal_and_gone_order_never_cancel_or_replace() {
    for (status, reply) in [
        (
            200,
            r#"{"retCode":10001,"retMsg":"PartialStopLoss set for Buy position should lower than base_price LastPrice","result":{}}"#,
        ),
        (
            200,
            r#"{"retCode":110001,"retMsg":"order not exists or too late to replace","result":{}}"#,
        ),
        (
            500,
            r#"{"retCode":110060,"retMsg":"Under full TP/SL mode, it is not allowed to modify TP/SL","result":{}}"#,
        ),
        (
            200,
            r#"{"retCode":110059,"retMsg":"Not allowed to modify the TP/SL of a partially filled open order","result":{}}"#,
        ),
        (
            200,
            r#"{"retCode":10006,"retMsg":"Too many visits","result":{}}"#,
        ),
        (
            200,
            r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"other"}}"#,
        ),
        (
            200,
            r#"{"retCode":110060,"retMsg":"not supported","result":{"orderId":"other"}}"#,
        ),
    ] {
        let (mut h, profile) = native_drag();
        let request = h.take("/v5/order/amend");
        h.reply(request.id, status, reply);
        assert!(
            matches!(h.result(91), Some(Err(_))),
            "{reply}: {:?}",
            h.done
        );
        assert!(!h.has_request(profile.cancel_path()), "{reply}");
        assert!(!h.has_request("/v5/position/trading-stop"), "{reply}");
        assert_eq!(h.engine.store().order("partial").unwrap().price, 90.);
    }
}

#[test]
fn native_partial_stop_unknown_transport_never_replays_or_falls_back() {
    let (mut h, profile) = native_drag();
    let request = h.take("/v5/order/amend");
    h.event(Event::HttpFailed {
        request: request.id,
        error: "connection lost after send",
    });
    h.advance(60_000.);
    assert!(!h.has_request("/v5/order/amend"));
    assert!(!h.has_request(profile.cancel_path()));
    assert!(!h.has_request("/v5/position/trading-stop"));
    assert!(h.unknown.contains(&91));
}

#[test]
fn native_partial_unsupported_refusal_echoing_a_foreign_order_never_falls_back() {
    let (mut h, profile) = native_drag();
    let request = h.take("/v5/order/amend");
    h.reply(
        request.id,
        200,
        r#"{"retCode":110060,"retMsg":"unsupported","result":{"orderId":"other","orderLinkId":""},"retExtInfo":{}}"#,
    );
    h.advance(1_000.);
    assert!(h.unknown.contains(&91), "{:?}", h.done);
    assert!(!h.has_request(profile.cancel_path()));
    assert!(!h.has_request("/v5/position/trading-stop"));
    assert_eq!(h.engine.store().order("partial").unwrap().price, 90.);
}

/// TEAL-1562: cancel and add again left the position without a stop for 0.67 s (live 2027-01-02).
#[test]
fn a_size_change_goes_in_place_and_never_cancels() {
    for (profile, kind) in PROFILES
        .into_iter()
        .flat_map(|profile| [(profile, "StopLoss"), (profile, "TakeProfit")])
    {
        for price in [None, Some(if kind == "StopLoss" { 95. } else { 105. })] {
            for (reply, accepted) in [
                (
                    r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"partial"}}"#,
                    true,
                ),
                (
                    r#"{"retCode":110060,"retMsg":"unsupported","result":{}}"#,
                    false,
                ),
            ] {
                let case = format!("{profile:?}/{kind}/{price:?}/{accepted}");
                let mut h = ready(profile);
                seed(&mut h, profile, "Sell", kind, "LastPrice", false, true);
                let before = h.engine.store().order("partial").unwrap().price;
                h.command(Command::AmendOrder {
                    command: 91,
                    id: "partial".into(),
                    price,
                    amount: Some(5.),
                });
                let request = h.take("/v5/order/amend");
                let sent = body(&request);
                assert!(sent.contains(r#""orderId":"partial""#), "{case}: {sent}");
                assert!(sent.contains(r#""qty":"5""#), "{case}: {sent}");
                let trigger = format!(r#""triggerPrice":"{}""#, price.unwrap_or(before));
                assert!(sent.contains(&trigger), "{case}: {sent}");
                h.reply(request.id, 200, reply);
                h.advance(250.);
                assert_eq!(h.result(91).unwrap().is_ok(), accepted, "{case}");
                if let Some(Err(error)) = h.result(91) {
                    let this = if kind == "StopLoss" {
                        "stop"
                    } else {
                        "take profit"
                    };
                    assert!(
                        error.contains(&format!("{this} is unchanged")),
                        "{case}: {error}"
                    );
                }
                assert!(!h.has_request(profile.cancel_path()), "{case}");
                assert!(!h.has_request("/v5/position/trading-stop"), "{case}");
            }
        }
    }
}

#[test]
fn an_unchanged_size_beside_a_new_price_is_a_price_change() {
    let profile = PROFILES[0];
    let mut h = ready(profile);
    seed(
        &mut h,
        profile,
        "Sell",
        "StopLoss",
        "LastPrice",
        false,
        true,
    );
    h.command(Command::AmendOrder {
        command: 91,
        id: "partial".into(),
        price: Some(95.),
        amount: Some(7.),
    });
    let request = h.take("/v5/order/amend");
    assert!(!body(&request).contains("qty"));
}

#[test]
fn size_zero_is_refused_before_anything_is_sent() {
    for profile in PROFILES {
        for price in [None, Some(95.)] {
            let mut h = ready(profile);
            seed(
                &mut h,
                profile,
                "Sell",
                "StopLoss",
                "MarkPrice",
                false,
                true,
            );
            amend(&mut h, price, Some(0.));
            assert_guard_refused(&h, "whole position");
            assert!(!h.has_request("/v5/order/amend"), "{profile:?}/{price:?}");
        }
    }
}

fn limit_stop(profile: Profile, side: &str, limit: f64, tick: f64) -> Harness {
    let mut h = ready(profile);
    seed(&mut h, profile, side, "StopLoss", "MarkPrice", false, true);
    let mut order = h.engine.store().order("partial").unwrap().clone();
    order.extra.get_or_insert_default().conditional_order_price = Some(limit);
    h.engine.store_mut().upsert_order(order);
    h.engine
        .store_mut()
        .update_markets(|market| market.precision.price = tick);
    h
}

/// The lead's rule (TEAL-1562): it stays a limit stop, and its limit never ends up on the worse
/// side of the trigger than before.
#[test]
fn a_moved_limit_stop_keeps_its_distance() {
    for profile in PROFILES {
        for (side, limit, tick, price, moved) in [
            ("Sell", 89.0, 0.5, 95.0, "94"),
            ("Buy", 111.0, 0.5, 105.0, "106"),
            // Off the tick: further from the trigger, which fills more easily.
            ("Sell", 89.3, 0.5, 95.0, "94"),
            ("Buy", 110.7, 0.5, 105.0, "106"),
            // A limit on the other side of the trigger stays there, no nearer a miss.
            ("Sell", 90.7, 0.5, 95.0, "95.5"),
            ("Buy", 109.3, 0.5, 105.0, "104.5"),
        ] {
            let case = format!("{profile:?}/{side}/{limit}");
            let mut h = limit_stop(profile, side, limit, tick);
            amend(&mut h, Some(price), None);
            let request = h.take("/v5/order/amend");
            let sent: serde_json::Value = serde_json::from_str(body(&request)).unwrap();
            assert_eq!(sent["triggerPrice"], price.to_string(), "{case}");
            assert_eq!(sent["price"], moved, "{case}");
            assert!(sent.get("qty").is_none(), "{case}");
            h.reply(
                request.id,
                200,
                r#"{"retCode":10001,"retMsg":"price refused","result":{}}"#,
            );
            assert!(h.result(91).unwrap().is_err(), "{case}");
            assert!(!h.has_request("/v5/order/cancel"), "{case}");
            assert!(!h.has_request("/v5/position/trading-stop"), "{case}");
        }
    }
}

#[test]
fn a_limit_stop_resized_keeps_its_prices() {
    let mut h = limit_stop(PROFILES[0], "Sell", 89.0, 0.5);
    amend(&mut h, None, Some(5.));
    let request = h.take("/v5/order/amend");
    let sent: serde_json::Value = serde_json::from_str(body(&request)).unwrap();
    assert_eq!(sent["qty"], "5");
    assert!(sent.get("price").is_none());
}
