//! TEALSTREET-NEXT-ETD (2026-12-03 05:53Z, Bybit Demo): dragging a short's partial stop
//! ended "has no stop: … the reference, order, or protected position changed after
//! cancellation". After a landed cancel, the old stop's row vetoes the replacement and
//! the put-back only on positive evidence of change: a fill, a different identity, or a
//! positive amount, trigger or limit price that differs. A field our own cancel's frame
//! carries differently, or leaves zero, is not that evidence. Sentry breadcrumbs held no
//! frames, so this replays the shapes that reproduce the incident's exact message.
use super::*;

const LINEAR: [Profile; 3] = [PROFILES[0], PROFILES[1], PROFILES[2]];

fn page(profile: Profile, rows: Vec<serde_json::Value>) -> String {
    serde_json::json!({"retCode":0,"result":{"category":profile.category(),"list":rows,"nextPageCursor":""}})
        .to_string()
}

/// The incident shape: a 0.01 Buy partial stop at 110 protecting a 0.01 short, mark 100.
fn short_stop(h: &mut Harness) -> safe_cex_engine::model::Order {
    h.message("/v5/private", r#"{"topic":"position","data":[{"category":"linear","symbol":"BTCUSDT","side":"Sell","size":"0.01","avgPrice":"100","markPrice":"100","leverage":"10","unrealisedPnl":"0","positionIdx":0}]}"#);
    h.message("/v5/private", r#"{"topic":"order","data":[{"category":"linear","symbol":"BTCUSDT","orderId":"partial","side":"Buy","orderType":"Market","orderStatus":"Untriggered","stopOrderType":"StopLoss","tpslMode":"Partial","qty":"0.01","cumExecQty":"0","cumExecValue":"0","avgPrice":"0","price":"0","leavesQty":"0.01","triggerPrice":"110","triggerBy":"MarkPrice","reduceOnly":true,"closeOnTrigger":true,"positionIdx":0}]}"#);
    set_reference_prices(h, 100.0, 100.0);
    h.engine.store().order("partial").unwrap().clone()
}

/// Our own cancel's private frame for the old stop, `fields` overriding its defaults.
fn own_cancel_frame(h: &mut Harness, status: &str, fields: &[(&str, serde_json::Value)]) {
    let mut row = serde_json::json!({"category":"linear","symbol":"BTCUSDT","orderId":"partial","side":"Buy","orderType":"Market","orderStatus":status,"cancelType":"CancelByUser","rejectReason":"EC_NoError","stopOrderType":"StopLoss","tpslMode":"Partial","qty":"0.01","cumExecQty":"0","cumExecValue":"0","avgPrice":"0","price":"0","leavesQty":"0","leavesValue":"0","triggerPrice":"110","triggerBy":"MarkPrice","reduceOnly":true,"closeOnTrigger":true,"positionIdx":0,"updatedTime":(h.now as u64 + 50).to_string()});
    for (key, value) in fields {
        row[*key] = value.clone();
    }
    h.message(
        "/v5/private",
        &serde_json::json!({"topic":"order","data":[row]}).to_string(),
    );
}

/// Drag the stop to 105, land the cancel, deliver `frame`, then answer the proof reads.
fn drag_with_frame(h: &mut Harness, profile: Profile, frame: impl FnOnce(&mut Harness)) {
    let original = short_stop(h);
    h.command(Command::AmendOrder {
        command: 91,
        id: "partial".into(),
        price: Some(105.0),
        amount: None,
    });
    h.refuse_native_amend();
    h.respond(
        profile.cancel_path(),
        200,
        r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"partial","list":[{"orderId":"partial"}]},"retExtInfo":{"list":[{"code":0,"msg":"OK"}]}}"#,
    );
    frame(h);
    let target = native_partial_target(h, profile, &original);
    h.respond("&orderId=partial", 200, &page(profile, vec![target]));
    for _ in 0..8 {
        if h.has_request("/v5/position/trading-stop") || h.result(91).is_some() {
            return;
        }
        if h.has_request("&openOnly=0&limit=50") {
            h.respond("&openOnly=0&limit=50", 200, &page(profile, vec![]));
        } else if h.has_request("/v5/order/history") {
            h.respond("/v5/order/history", 200, &page(profile, vec![]));
        } else if h.has_request("&orderId=partial") {
            h.respond("&orderId=partial", 200, &page(profile, vec![]));
        } else {
            h.advance(200.0);
        }
    }
}

fn stop_writes(h: &Harness) -> Vec<serde_json::Value> {
    h.requests
        .iter()
        .filter(|request| request.url.contains("/v5/position/trading-stop"))
        .map(|request| serde_json::from_str(body(request)).unwrap())
        .collect()
}

fn failure(h: &Harness) -> &safe_cex_engine::VenueError {
    h.notices
        .iter()
        .find_map(|notice| match notice {
            safe_cex_engine::Notice::CommandFailed { command: 91, error } => Some(error),
            _ => None,
        })
        .unwrap_or_else(|| panic!("command 91 did not fail: {:?}", h.result(91)))
}

/// Fields our own cancel's frame may carry differently from the stored row, or zero.
fn benign_drift() -> Vec<(&'static str, Vec<(&'static str, serde_json::Value)>)> {
    vec![
        ("timeInForce", vec![("timeInForce", "IOC".into())]),
        ("orderLinkId", vec![("orderLinkId", "tpsl-link".into())]),
        ("closeOnTrigger", vec![("closeOnTrigger", false.into())]),
        ("reduceOnly", vec![("reduceOnly", false.into())]),
        ("zero qty", vec![("qty", "0".into())]),
        ("zero trigger", vec![("triggerPrice", "0".into())]),
        ("blank trigger source", vec![("triggerBy", "".into())]),
        (
            "all at once",
            vec![
                ("timeInForce", "IOC".into()),
                ("orderLinkId", "tpsl-link".into()),
                ("closeOnTrigger", false.into()),
                ("qty", "0".into()),
                ("triggerPrice", "0".into()),
            ],
        ),
    ]
}

#[test]
fn etd_replay_own_cancel_frame_drift_still_places_the_replacement() {
    let mut failures = Vec::new();
    for profile in LINEAR {
        for status in ["Cancelled", "Deactivated"] {
            for (drift, fields) in benign_drift() {
                let shape = format!("{profile:?}/{status}/{drift}");
                let mut h = ready(profile);
                drag_with_frame(&mut h, profile, |h| own_cancel_frame(h, status, &fields));
                let writes = stop_writes(&h);
                if writes.len() != 1 || writes[0]["stopLoss"] != "105" {
                    failures.push(format!(
                        "{shape}: replacement vetoed: writes={writes:?} result={:?}",
                        h.result(91)
                    ));
                    continue;
                }
                assert_eq!(writes[0]["slSize"], "0.01", "{shape}");
                h.respond("/v5/position/trading-stop", 200, OK);
                if !h.result(91).is_some_and(Result::is_ok) {
                    failures.push(format!("{shape}: {:?}", h.result(91)));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn etd_replay_own_cancel_frame_drift_still_puts_the_old_stop_back() {
    let mut failures = Vec::new();
    for profile in LINEAR {
        for (drift, fields) in benign_drift() {
            let shape = format!("{profile:?}/{drift}");
            let mut h = ready(profile);
            drag_with_frame(&mut h, profile, |h| {
                own_cancel_frame(h, "Deactivated", &fields)
            });
            if stop_writes(&h).len() != 1 {
                failures.push(format!("{shape}: replacement vetoed: {:?}", h.result(91)));
                continue;
            }
            h.respond(
                "/v5/position/trading-stop",
                200,
                r#"{"retCode":10001,"retMsg":"replacement refused","result":{}}"#,
            );
            h.advance(200.0);
            let writes = stop_writes(&h);
            if writes.len() != 1 || writes[0]["stopLoss"] != "110" {
                failures.push(format!(
                    "{shape}: put-back vetoed: writes={writes:?} result={:?}",
                    h.result(91)
                ));
                continue;
            }
            assert_eq!(writes[0]["slSize"], "0.01", "{shape}");
            h.respond("/v5/position/trading-stop", 200, OK);
            if failure(&h).protection != Some(safe_cex_engine::error::Protection::Restored) {
                failures.push(format!("{shape}: {:?}", failure(&h)));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Controls: positive evidence that the old stop changed still blocks both writes, and
/// the edit ends saying plainly that the position has no stop. Nothing is resent.
#[test]
fn positive_evidence_of_change_still_blocks_both_writes() {
    let mut failures = Vec::new();
    for profile in LINEAR {
        for (change, status, fields) in [
            (
                "fill",
                "Cancelled",
                vec![
                    ("cumExecQty", "0.004".into()),
                    ("cumExecValue", "0.44".into()),
                ],
            ),
            ("executed", "Filled", vec![("cumExecQty", "0.01".into())]),
            ("other amount", "Cancelled", vec![("qty", "0.02".into())]),
            (
                "other trigger",
                "Deactivated",
                vec![("triggerPrice", "120".into())],
            ),
            (
                "other trigger source",
                "Deactivated",
                vec![("triggerBy", "LastPrice".into())],
            ),
            (
                "live with other amount",
                "Untriggered",
                vec![("qty", "0.02".into()), ("leavesQty", "0.02".into())],
            ),
            (
                "other kind",
                "Deactivated",
                vec![("stopOrderType", "TakeProfit".into())],
            ),
            (
                "limit price",
                "Deactivated",
                vec![("orderType", "Limit".into()), ("price", "112".into())],
            ),
        ] {
            let shape = format!("{profile:?}/{change}");
            let mut h = ready(profile);
            drag_with_frame(&mut h, profile, |h| own_cancel_frame(h, status, &fields));
            let writes = stop_writes(&h);
            if !writes.is_empty() {
                failures.push(format!("{shape}: a write went out: {writes:?}"));
                continue;
            }
            match h.result(91) {
                Some(Err(error)) if error.contains("position has no stop") => {}
                other => failures.push(format!("{shape}: {other:?}")),
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Real changes the incident's wording also covers, pinned so the fix cannot hide
/// them. The mark crossing both triggers refuses the replacement but puts the old stop
/// back for Bybit to judge (TEALSTREET-NEXT-EVZ); a closed short sends nothing and is
/// not told it "has no stop".
#[test]
fn a_real_post_cancel_change_refuses_the_replacement_but_never_hides_it() {
    let profile = PROFILES[1];
    let mut h = ready(profile);
    drag_with_frame(&mut h, profile, |h| set_reference_prices(h, 111.0, 111.0));
    for _ in 0..8 {
        if h.has_request("/v5/position/trading-stop") || h.result(91).is_some() {
            break;
        }
        h.advance(200.0);
    }
    let request = h.take("/v5/position/trading-stop");
    let put_back: serde_json::Value = serde_json::from_str(body(&request)).unwrap();
    assert_eq!(
        put_back["stopLoss"], "110",
        "the exact old stop: {put_back}"
    );
    h.reply(request.id, 200, OK);
    let error = failure(&h);
    assert_eq!(
        error.protection,
        Some(safe_cex_engine::error::Protection::Restored)
    );
    assert!(error.message.contains("stop is unchanged"), "{error:?}");
    assert!(!h.unknown.contains(&91));
    assert!(stop_writes(&h).is_empty(), "nothing else is sent");

    let mut h = ready(profile);
    drag_with_frame(&mut h, profile, |h| {
        h.message("/v5/private", r#"{"topic":"position","data":[{"category":"linear","symbol":"BTCUSDT","side":"","size":"0","avgPrice":"0","markPrice":"101","leverage":"10","unrealisedPnl":"0","positionIdx":0}]}"#);
    });
    let expected = "Your BTCUSDT short position appears closed: its stop was cancelled and no replacement was placed. Check your positions on Bybit.";
    assert!(stop_writes(&h).is_empty());
    let error = failure(&h);
    assert_eq!(
        error.protection,
        Some(safe_cex_engine::error::Protection::Unprotected)
    );
    assert!(!h.unknown.contains(&91));
    assert_eq!(error.message, expected);
    assert_eq!(h.result(91), Some(&Err(expected.to_owned())));
}
