//! TEAL-1562: an order dragged across the price becomes the other kind, which no edit in place
//! can do. The new one is set first, and the old one is cancelled only once Bybit accepted it.
use super::*;

const ADD: &str = "/v5/position/trading-stop";

fn stop_dragged_up(profile: Profile) -> Harness {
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
    amend(&mut h, Some(110.0), None);
    h
}

fn rests(h: &Harness) -> bool {
    h.engine.store().order("partial").unwrap().status == OrderStatus::Open
}

fn error(h: &Harness) -> &String {
    h.result(91).unwrap().as_ref().unwrap_err()
}

#[test]
fn the_new_order_goes_first_and_keeps_the_raw_price_and_the_size() {
    for profile in PROFILES {
        for (side, kind, price, field, by) in [
            ("Sell", "StopLoss", 100.049, "takeProfit", "tpTriggerBy"),
            ("Sell", "TakeProfit", 99.95, "stopLoss", "slTriggerBy"),
            ("Buy", "StopLoss", 99.95, "takeProfit", "tpTriggerBy"),
            ("Buy", "TakeProfit", 100.049, "stopLoss", "slTriggerBy"),
        ] {
            for amount in [None, Some(5.0)] {
                let case = format!("{profile:?}/{side}/{kind}/{amount:?}");
                let mut h = ready(profile);
                seed(&mut h, profile, side, kind, "IndexPrice", false, true);
                amend(&mut h, Some(price), amount);
                assert!(
                    !h.has_request("/v5/order"),
                    "{case}: nothing is cancelled yet"
                );
                let request = h.take(ADD);
                let sent: serde_json::Value = serde_json::from_str(body(&request)).unwrap();
                assert_eq!(sent[field], price.to_string(), "{case}");
                let default = if field == "stopLoss" {
                    "MarkPrice"
                } else {
                    "LastPrice"
                };
                assert_eq!(sent[by], default, "{case}");
                let size = if field == "stopLoss" {
                    "slSize"
                } else {
                    "tpSize"
                };
                assert_eq!(sent[size], amount.map_or("7", |_| "5"), "{case}");
                assert_eq!(sent["tpslMode"], "Partial", "{case}");
                h.reply(request.id, 200, OK);
                let cancel = h.take(profile.cancel_path());
                assert!(body(&cancel).contains(r#""orderId":"partial""#), "{case}");
                h.reply(cancel.id, 200, r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"partial"},"retExtInfo":{"list":[{"code":0,"msg":"OK"}]}}"#);
                assert!(
                    matches!(h.result(91), Some(Ok(_))),
                    "{case}: {:?}",
                    h.result(91)
                );
            }
        }
    }
}

#[test]
fn a_refused_new_order_leaves_the_old_one_and_says_why() {
    for (code, text) in [
        (
            110061,
            "set stopLoss takeProfit exceeds the limit oldTpNum+oldStNum+newNum=(1 the num is tp+sl) > 20 So set fail",
        ),
        (
            10001,
            "TakeProfit set for Buy position should be higher than base_price",
        ),
    ] {
        for profile in PROFILES {
            let mut h = stop_dragged_up(profile);
            h.respond(
                ADD,
                200,
                &format!(r#"{{"retCode":{code},"retMsg":"{text}","result":{{}}}}"#),
            );
            h.advance(2_000.);
            assert!(!h.has_request("/v5/order/cancel"), "{profile:?}/{code}");
            assert!(!h.has_request(ADD), "{profile:?}/{code}: no second try");
            assert!(rests(&h), "{profile:?}/{code}");
            let error = error(&h);
            assert!(error.contains("stop is unchanged"), "{error}");
            assert!(error.contains("new take profit was not set"), "{error}");
            assert_eq!(
                error.contains("20 stops and take profits"),
                code == 110061,
                "{error}"
            );
        }
    }
}

#[test]
fn an_unanswered_new_order_cancels_nothing_and_names_both() {
    for profile in PROFILES {
        for lost in [false, true] {
            let mut h = stop_dragged_up(profile);
            let request = h.take(ADD);
            if lost {
                h.event(Event::HttpFailed {
                    request: request.id,
                    error: "lost",
                });
            } else {
                h.reply(request.id, 500, "");
            }
            h.advance(2_000.);
            assert!(!h.has_request("/v5/order/cancel"), "{profile:?}/{lost}");
            assert!(rests(&h), "{profile:?}/{lost}");
            assert!(h.unknown.contains(&91), "{profile:?}/{lost}");
            let error = error(&h);
            assert!(
                error.contains("stop was not cancelled"),
                "{profile:?}/{lost}: {error}"
            );
            assert!(
                error.contains("new take profit, which may still be open"),
                "{error}"
            );
        }
    }
}

#[test]
fn a_cancel_that_fails_leaves_both_and_says_so() {
    for profile in PROFILES {
        for answer in ["refused", "lost"] {
            let mut h = stop_dragged_up(profile);
            h.respond(ADD, 200, OK);
            let cancel = h.take(profile.cancel_path());
            if answer == "lost" {
                h.event(Event::HttpFailed {
                    request: cancel.id,
                    error: "lost",
                });
            } else if profile.variant.is_hyro() {
                h.reply(
                    cancel.id,
                    200,
                    r#"{"retCode":10001,"retMsg":"cancel refused"}"#,
                );
            } else {
                h.reply(cancel.id, 200, r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"orderId":"partial"}]},"retExtInfo":{"list":[{"code":10001,"msg":"cancel refused"}]}}"#);
            }
            h.advance(2_000.);
            assert!(!h.has_request(ADD), "{profile:?}/{answer}");
            assert!(!h.has_request("/v5/order/cancel"), "{profile:?}/{answer}");
            let error = error(&h);
            assert!(
                error.contains("take profit is set"),
                "{profile:?}/{answer}: {error}"
            );
            assert!(error.contains("old stop"), "{profile:?}/{answer}: {error}");
            assert!(error.contains("may still be open"), "{answer}: {error}");
            assert_eq!(h.unknown.contains(&91), answer == "lost", "{profile:?}");
        }
    }
}

/// The old stop can fire between the two writes: the position has changed, so the trader is told.
#[test]
fn an_old_stop_that_fired_before_its_cancel_is_told() {
    for profile in PROFILES {
        for listed in [true, false] {
            let mut h = stop_dragged_up(profile);
            h.respond(ADD, 200, OK);
            let cancel = h.take(profile.cancel_path());
            if !listed {
                h.engine.store_mut().set_orders(Vec::new());
            }
            h.reply(
                cancel.id,
                200,
                if profile.variant.is_hyro() {
                    r#"{"retCode":110001,"retMsg":"order not exists or too late to cancel","result":{}}"#
                } else {
                    r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"orderId":"partial"}]},"retExtInfo":{"list":[{"code":110001,"msg":"order not exists or too late to cancel"}]}}"#
                },
            );
            h.advance(2_000.);
            let case = format!("{profile:?}/{listed}");
            assert!(
                matches!(h.result(91), Some(Ok(_))),
                "{case}: {:?}",
                h.result(91)
            );
            let [(91, told)] = h.command_errors.as_slice() else {
                panic!("{case}: {:?}", h.command_errors);
            };
            assert!(told.contains("old BTCUSD"), "{case}: {told}");
            assert!(told.contains("stop already triggered"), "{case}: {told}");
            assert!(
                told.contains("new take profit may still be open"),
                "{case}: {told}"
            );
        }
    }
}

#[test]
fn other_orders_on_the_position_are_left_alone() {
    let profile = PROFILES[0];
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
    let mut other = h.engine.store().order("partial").unwrap().clone();
    other.id = "other".into();
    other.price = 80.0;
    h.engine.store_mut().upsert_order(other);
    amend(&mut h, Some(110.0), None);
    h.respond(ADD, 200, OK);
    let cancel = h.take(profile.cancel_path());
    assert!(!body(&cancel).contains("other"));
}

#[test]
fn one_that_would_trigger_at_once_is_refused_before_anything_is_sent() {
    let profile = PROFILES[0];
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
    // Above the mark price, so a take profit, and that one goes by the last price.
    set_reference_prices(&mut h, 100.0, 120.0);
    amend(&mut h, Some(110.0), None);
    assert_guard_refused(&h, "would trigger at once");
}
