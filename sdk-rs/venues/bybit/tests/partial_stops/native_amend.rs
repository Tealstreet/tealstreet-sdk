//! TEAL-312: a stop drag must not cancel protection before trying native amend.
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
fn native_partial_trigger_rounds_to_tick_and_preserves_raw_fallback() {
    let (mut h, profile) = half_tick_stop();
    h.command(Command::AmendOrder {
        command: 91,
        id: "partial".into(),
        price: Some(95.3),
        amount: None,
    });
    let request = h.take("/v5/order/amend");
    assert!(body(&request).contains(r#""triggerPrice":"95.5""#));
    h.reply(
        request.id,
        200,
        r#"{"retCode":110060,"retMsg":"unsupported","result":{}}"#,
    );
    h.advance(250.);
    // The legacy request and its protection checks still use the raw drag price.
    set_reference_prices(&mut h, 100.0, 95.4);
    accept_cancel(&mut h, profile);
    let replacement = h.take("/v5/position/trading-stop");
    assert!(body(&replacement).contains(r#""stopLoss":"95.3""#));
    h.reply(replacement.id, 200, OK);
    assert!(matches!(h.result(91), Some(Ok(_))));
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
fn native_partial_rounded_trigger_is_rechecked_at_release() {
    use safe_cex_engine::request_context::Prepared;
    let (mut h, _) = half_tick_stop();
    h.engine
        .handle_command(
            h.now,
            Command::AmendOrder {
                command: 91,
                id: "partial".into(),
                price: Some(95.3),
                amount: None,
            },
            None,
        )
        .unwrap();
    let preparation = take_partial_preparation(&mut h, "/v5/order/amend");
    set_reference_prices(&mut h, 100.0, 95.4);
    h.engine.http_prepared(
        h.now,
        preparation,
        Prepared {
            id: preparation.attempt().request.0,
            expires_at: None,
        },
    );
    h.collect();
    assert_guard_refused(&h, "last price 95.4");
    assert!(!h.has_request("/v5/order/amend"));
}

#[test]
fn price_only_limit_partial_drag_keeps_the_existing_market_replacement_path() {
    for profile in PROFILES {
        for kind in ["StopLoss", "TakeProfit"] {
            let mut h = ready(profile);
            seed_limit_partial(&mut h, profile, kind);
            h.command(Command::AmendOrder {
                command: 91,
                id: "partial".into(),
                price: Some(if kind == "StopLoss" { 85.0 } else { 115.0 }),
                amount: None,
            });
            assert!(!h.has_request("/v5/order/amend"), "{profile:?} {kind}");
            accept_cancel(&mut h, profile);
            let request = h.take("/v5/position/trading-stop");
            let wire: serde_json::Value = serde_json::from_str(body(&request)).unwrap();
            assert_eq!(wire["tpslMode"], "Partial");
            assert_eq!(
                wire[if kind == "StopLoss" {
                    "stopLoss"
                } else {
                    "takeProfit"
                }],
                if kind == "StopLoss" { "85" } else { "115" }
            );
            for field in ["slOrderType", "tpOrderType", "slLimitPrice", "tpLimitPrice"] {
                assert!(wire.get(field).is_none(), "legacy TS omits {field}");
            }
            h.reply(request.id, 200, OK);
            assert!(matches!(h.result(91), Some(Ok(_))));
        }
    }
}

#[test]
fn price_only_inverse_partial_drag_keeps_the_existing_replacement_path() {
    for profile in PROFILES.into_iter().filter(|profile| profile.inverse()) {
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
            price: Some(95.0),
            amount: None,
        });
        assert!(!h.has_request("/v5/order/amend"), "{profile:?}");
        accept_cancel(&mut h, profile);
        let request = h.take("/v5/position/trading-stop");
        let wire: serde_json::Value = serde_json::from_str(body(&request)).unwrap();
        assert_eq!(wire["category"], "inverse");
        assert_eq!(wire["stopLoss"], "95");
        h.reply(request.id, 200, OK);
        assert!(matches!(h.result(91), Some(Ok(_))));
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
fn native_partial_auth_refusals_never_resend_or_fall_back() {
    for code in [10002, 10004] {
        let (mut h, profile) = native_drag();
        let request = h.take("/v5/order/amend");
        h.reply(
            request.id,
            200,
            &format!(r#"{{"retCode":{code},"retMsg":"authentication refused","result":{{}},"retExtInfo":{{}},"time":1000}}"#),
        );
        h.advance(1_000.);
        assert!(!h.has_request("/v5/order/amend"), "{code}");
        assert!(!h.has_request(profile.cancel_path()), "{code}");
        assert!(!h.has_request("/v5/position/trading-stop"), "{code}");
        assert!(matches!(h.result(91), Some(Err(_))), "{code}: {:?}", h.done);
        assert_eq!(h.engine.store().order("partial").unwrap().price, 90.);
    }
}

#[test]
fn native_partial_stop_unsupported_refusal_uses_the_existing_protected_fallback() {
    let (mut h, profile) = native_drag();
    let request = h.take("/v5/order/amend");
    h.reply(request.id, 200, r#"{"retCode":110060,"retMsg":"Under full TP/SL mode, it is not allowed to modify TP/SL","result":{}}"#);
    h.advance(250.);
    assert!(
        h.has_request(profile.cancel_path()),
        "done={:?}, notices={:?}, requests={:?}",
        h.done,
        h.notices,
        h.requests
    );
    assert!(!h.has_request("/v5/position/trading-stop"));
    accept_cancel(&mut h, profile);
    let replacement = h.take("/v5/position/trading-stop");
    assert!(body(&replacement).contains(r#""stopLoss":"95""#));
    h.reply(replacement.id, 200, OK);
    assert!(matches!(h.result(91), Some(Ok(_))), "{:?}", h.done);
}

#[test]
fn malformed_native_partial_refusals_never_authorize_cancellation() {
    for (result, ext) in [
        (r#"{"orderId":"other","orderLinkId":3}"#, "{}"),
        (r#"{"orderId":"partial","orderLinkId":3}"#, "{}"),
        (r#"{"orderId":"partial","orderId":"partial"}"#, "{}"),
        ("{}", r#"{"list":[],"list":[]}"#),
        ("{}", r#"{"list":3}"#),
        ("{}", r#"{"orderId":"other","orderLinkId":3}"#),
        ("{}", r#"{"unknown":null}"#),
        (r#"{"unknown":null}"#, "{}"),
    ] {
        let (mut h, profile) = native_drag();
        let request = h.take("/v5/order/amend");
        let reply = format!(
            r#"{{"retCode":110060,"retMsg":"unsupported","result":{result},"retExtInfo":{ext}}}"#
        );
        h.reply(request.id, 200, &reply);
        h.advance(1_000.);
        assert!(h.unknown.contains(&91), "{reply}: {:?}", h.done);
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
fn native_partial_stop_rechecks_reference_before_physical_release() {
    use safe_cex_engine::request_context::Prepared;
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
        .handle_command(
            h.now,
            Command::AmendOrder {
                command: 91,
                id: "partial".into(),
                price: Some(95.),
                amount: None,
            },
            None,
        )
        .unwrap();
    let preparation = take_partial_preparation(&mut h, "/v5/order/amend");
    set_reference_prices(&mut h, 100., 94.);
    h.engine.http_prepared(
        h.now,
        preparation,
        Prepared {
            id: preparation.attempt().request.0,
            expires_at: None,
        },
    );
    h.collect();
    assert_guard_refused(&h, "last price 94");
    assert!(!h.has_request("/v5/order/amend"));
}

#[test]
fn native_partial_unsupported_refusal_echoing_its_own_order_uses_the_protected_fallback() {
    let (mut h, profile) = native_drag();
    let request = h.take("/v5/order/amend");
    h.reply(
        request.id,
        200,
        r#"{"retCode":110060,"retMsg":"unsupported","result":{"orderId":"partial","orderLinkId":""},"retExtInfo":{}}"#,
    );
    h.advance(250.);
    assert!(
        h.has_request(profile.cancel_path()),
        "done={:?}, unknown={:?}",
        h.done,
        h.unknown
    );
    accept_cancel(&mut h, profile);
    let replacement = h.take("/v5/position/trading-stop");
    assert!(body(&replacement).contains(r#""stopLoss":"95""#));
    h.reply(replacement.id, 200, OK);
    assert!(matches!(h.result(91), Some(Ok(_))), "{:?}", h.done);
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
    for kind in ["StopLoss", "TakeProfit"] {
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
                let case = format!("{kind}/{price:?}/{accepted}");
                let profile = PROFILES[0];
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
