//! TEAL-1550: Bybit ends a stop and its take profit together, so the one that stays is added
//! again before the other is cancelled.
use super::*;

const STOP_ADDED: &str = "/v5/position/trading-stop";
const LINEAR: Profile = PROFILES[0];

fn row(id: &str, kind: &str, size: &str, created: &str) -> String {
    let price = if kind == "PartialStopLoss" {
        "90"
    } else {
        "110"
    };
    format!(
        r#"{{"category":"linear","symbol":"BTCUSDT","orderId":"{id}","side":"Sell","orderType":"Market","orderStatus":"Untriggered","stopOrderType":"{kind}","tpslMode":"Partial","qty":"{size}","cumExecQty":"0","cumExecValue":"0","avgPrice":"0","price":"0","leavesQty":"{size}","triggerPrice":"{price}","triggerBy":"MarkPrice","reduceOnly":true,"closeOnTrigger":true,"positionIdx":0,"createdTime":"{created}"}}"#
    )
}

fn with(rows: &[String]) -> Harness {
    let mut h = ready(LINEAR);
    h.message("/v5/private", r#"{"topic":"position","data":[{"category":"linear","symbol":"BTCUSDT","side":"Buy","size":"20","avgPrice":"100","markPrice":"100","leverage":"10","unrealisedPnl":"0","positionIdx":0}]}"#);
    h.message(
        "/v5/private",
        &format!(r#"{{"topic":"order","data":[{}]}}"#, rows.join(",")),
    );
    h
}

fn pair() -> Harness {
    with(&[
        row("sl", "PartialStopLoss", "7", "1000"),
        row("tp", "PartialTakeProfit", "7", "1000"),
    ])
}

fn cancel(h: &mut Harness, ids: &[&str]) {
    h.command(Command::CancelOrders {
        command: 91,
        ids: ids.iter().map(|id| (*id).to_owned()).collect(),
    });
}

fn cancels(h: &mut Harness) -> HttpRequest {
    h.take("/v5/order/cancel-batch")
}

#[test]
fn the_half_that_stays_is_added_again_before_the_other_is_cancelled() {
    for (gone, size, level, other) in [
        ("tp", r#""slSize":"7""#, r#""stopLoss":"90""#, "takeProfit"),
        ("sl", r#""tpSize":"7""#, r#""takeProfit":"110""#, "stopLoss"),
    ] {
        let mut h = pair();
        cancel(&mut h, &[gone]);
        assert!(
            !h.has_request("/v5/order/cancel"),
            "{gone}: nothing is cancelled first"
        );
        let added = h.take(STOP_ADDED);
        for part in [size, level, r#""tpslMode":"Partial""#] {
            assert!(body(&added).contains(part), "{gone}: {}", body(&added));
        }
        assert!(!body(&added).contains(other), "{gone}: {}", body(&added));
        h.reply(added.id, 200, OK);
        let sent = cancels(&mut h);
        assert!(body(&sent).contains(&format!(r#""orderId":"{gone}""#)));
        assert_eq!(body(&sent).matches("orderId").count(), 1);
        assert!(!h.has_request(STOP_ADDED));
        // Bybit names the old order it ended too. That is a full success, with nothing to warn of.
        let other = if gone == "tp" { "sl" } else { "tp" };
        h.reply(
            sent.id,
            200,
            &format!(
                r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{{"orderId":"{gone}"}},{{"orderId":"{other}"}}]}},"retExtInfo":{{"list":[{{"code":0,"msg":"OK"}},{{"code":0,"msg":"OK"}}]}}}}"#
            ),
        );
        assert!(h.result(91).unwrap().is_ok(), "{gone}: {:?}", h.result(91));
        assert!(!format!("{:?}", h.logs).contains("Bybit removed"), "{gone}");
    }
}

#[test]
fn nothing_is_cancelled_when_the_new_order_is_refused_or_unanswered() {
    for (reply, says) in [
        (
            r#"{"retCode":10001,"retMsg":"too many orders"}"#,
            "Both orders are unchanged",
        ),
        // Live 2027-01-01: Bybit holds at most 20 stops and take profits for one market.
        (
            r#"{"retCode":110061,"retMsg":"set stopLoss takeProfit exceeds the limit oldTpNum+oldStNum+newNum=(1 the num is tp+sl) > 20 So set fail"}"#,
            "Both orders are unchanged",
        ),
        (
            r#"{"retCode":34040,"retMsg":"not modified"}"#,
            "was not cancelled",
        ),
        (
            r#"{"retCode":10000,"retMsg":"server timeout"}"#,
            "for a second stop",
        ),
    ] {
        let mut h = pair();
        cancel(&mut h, &["tp"]);
        let added = h.take(STOP_ADDED);
        h.reply(added.id, 200, reply);
        let error = h.result(91).unwrap().as_ref().unwrap_err();
        assert!(error.contains(says), "{reply}: {error}");
        assert!(!h.has_request("/v5/order/cancel"), "{reply}");
        for id in ["sl", "tp"] {
            assert!(h.engine.store().order(id).is_some(), "{reply}: {id}");
        }
    }
}

#[test]
fn cancelling_both_halves_adds_nothing() {
    let mut h = pair();
    cancel(&mut h, &["tp", "sl"]);
    assert!(!h.has_request(STOP_ADDED));
    assert_eq!(body(&cancels(&mut h)).matches("orderId").count(), 2);
}

#[test]
fn only_an_order_that_may_be_bound_is_added_again() {
    for (why, stop, added) in [
        (
            "another time",
            row("sl", "PartialStopLoss", "7", "2000"),
            false,
        ),
        (
            "another size",
            row("sl", "PartialStopLoss", "6", "1000"),
            false,
        ),
        (
            "same kind",
            row("sl", "PartialTakeProfit", "7", "1000"),
            false,
        ),
        (
            "time not known",
            row("sl", "PartialStopLoss", "7", ""),
            true,
        ),
    ] {
        let mut h = with(&[stop, row("tp", "PartialTakeProfit", "7", "1000")]);
        cancel(&mut h, &["tp"]);
        assert_eq!(h.has_request(STOP_ADDED), added, "{why}");
        assert_eq!(h.has_request("/v5/order/cancel-batch"), !added, "{why}");
    }
}

#[test]
fn one_refused_pair_does_not_hold_back_another() {
    let mut h = with(&[
        row("sl1", "PartialStopLoss", "7", "1000"),
        row("tp1", "PartialTakeProfit", "7", "1000"),
        row("sl2", "PartialStopLoss", "5", "2000"),
        row("tp2", "PartialTakeProfit", "5", "2000"),
    ]);
    cancel(&mut h, &["tp1", "tp2"]);
    let first = h.take(STOP_ADDED);
    assert!(body(&first).contains(r#""slSize":"7""#));
    h.reply(first.id, 200, r#"{"retCode":10001,"retMsg":"refused"}"#);
    let second = h.take(STOP_ADDED);
    assert!(body(&second).contains(r#""slSize":"5""#));
    h.reply(second.id, 200, OK);
    let sent = cancels(&mut h);
    assert!(body(&sent).contains("tp2") && !body(&sent).contains("tp1"));
}

#[test]
fn a_bound_stop_moves_in_place_and_its_size_is_refused() {
    let amend = |price, amount| {
        let mut h = pair();
        h.command(Command::AmendOrder {
            command: 91,
            id: "sl".into(),
            price,
            amount,
        });
        h
    };
    let mut h = amend(Some(95.), None);
    let moved = h.take("/v5/order/amend");
    h.reply(
        moved.id,
        200,
        r#"{"retCode":110060,"retMsg":"unsupported","result":{}}"#,
    );
    h.advance(250.);
    assert!(h.result(91).unwrap().is_err());
    assert!(
        !h.has_request("/v5/order/cancel"),
        "a refused move never cancels the pair"
    );

    let h = amend(None, Some(5.));
    let error = h.result(91).unwrap().as_ref().unwrap_err();
    assert!(error.contains("Cancel the take profit first"), "{error}");
    assert!(!h.has_request("/v5/order") && !h.has_request(STOP_ADDED));
}

#[test]
fn an_order_of_its_own_changes_size_and_price_in_place() {
    for (price, amount) in [(None, Some(5.)), (Some(95.), Some(5.)), (Some(95.), None)] {
        let mut h = with(&[
            row("sl", "PartialStopLoss", "7", "2000"),
            row("tp", "PartialTakeProfit", "7", "1000"),
        ]);
        h.command(Command::AmendOrder {
            command: 91,
            id: "sl".into(),
            price,
            amount,
        });
        let sent = h.take("/v5/order/amend");
        let sent = body(&sent);
        assert!(sent.contains(r#""orderId":"sl""#), "{price:?}/{amount:?}");
        assert_eq!(
            sent.contains(r#""qty":"5""#),
            amount.is_some(),
            "{price:?}/{amount:?}"
        );
        assert!(
            !h.has_request("/v5/order/cancel"),
            "{price:?}/{amount:?}: nothing is cancelled for it"
        );
        assert!(h.result(91).is_none(), "{price:?}/{amount:?}");
    }
}

#[test]
fn a_half_that_already_ended_is_not_added_again() {
    // One that triggered still counts as open until it fills, so it is added again.
    for (status, added) in [
        ("Triggered", true),
        ("Filled", false),
        ("Deactivated", false),
    ] {
        let mut h = pair();
        let ended = row("sl", "PartialStopLoss", "7", "1000")
            .replace("Untriggered", status)
            .replace(r#""leavesQty":"7""#, r#""leavesQty":"0""#);
        h.message(
            "/v5/private",
            &format!(r#"{{"topic":"order","data":[{ended}]}}"#),
        );
        cancel(&mut h, &["tp"]);
        assert_eq!(h.has_request(STOP_ADDED), added, "{status}");
        assert_eq!(h.has_request("/v5/order/cancel-batch"), !added, "{status}");
    }
}

#[test]
fn a_partly_filled_half_is_added_again_for_what_is_left() {
    let part = row("sl", "PartialStopLoss", "7", "1000")
        .replace("Untriggered", "PartiallyFilled")
        .replace(r#""cumExecQty":"0""#, r#""cumExecQty":"3""#)
        .replace(r#""leavesQty":"7""#, r#""leavesQty":"4""#);
    let mut h = with(&[part, row("tp", "PartialTakeProfit", "7", "1000")]);
    cancel(&mut h, &["tp"]);
    let added = h.take(STOP_ADDED);
    assert!(body(&added).contains(r#""slSize":"4""#), "{}", body(&added));
}

#[test]
fn a_half_bybit_ends_unasked_is_told() {
    let mut h = with(&[
        row("sl", "PartialStopLoss", "7", "2000"),
        row("tp", "PartialTakeProfit", "7", "1000"),
    ]);
    cancel(&mut h, &["tp"]);
    let sent = cancels(&mut h);
    h.reply(
        sent.id,
        200,
        r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"orderId":"tp"},{"orderId":"sl"}]},"retExtInfo":{"list":[{"code":0,"msg":"OK"},{"code":0,"msg":"OK"}]}}"#,
    );
    let logs = format!("{:?}", h.logs);
    assert!(logs.contains("Bybit removed your BTCUSDT stop"), "{logs}");
}

#[test]
fn an_inverse_pair_is_kept_the_same_way() {
    for profile in [PROFILES[3], PROFILES[4]] {
        let mut h = ready(profile);
        let inverse = |text: &str| {
            text.replace("linear", "inverse")
                .replace("BTCUSDT", "BTCUSD")
        };
        h.message("/v5/private", &inverse(r#"{"topic":"position","data":[{"category":"linear","symbol":"BTCUSDT","side":"Buy","size":"20","avgPrice":"100","markPrice":"100","leverage":"10","unrealisedPnl":"0","positionIdx":0}]}"#));
        let rows = [
            row("sl", "PartialStopLoss", "7", "1000"),
            row("tp", "PartialTakeProfit", "7", "1000"),
        ];
        h.message(
            "/v5/private",
            &inverse(&format!(
                r#"{{"topic":"order","data":[{}]}}"#,
                rows.join(",")
            )),
        );
        cancel(&mut h, &["tp"]);
        let added = h.take(STOP_ADDED);
        for part in [
            r#""category":"inverse""#,
            r#""symbol":"BTCUSD""#,
            r#""slSize":"7""#,
        ] {
            assert!(body(&added).contains(part), "{profile:?}: {}", body(&added));
        }
        h.reply(added.id, 200, OK);
        assert!(
            body(&cancels(&mut h)).contains(r#""orderId":"tp""#),
            "{profile:?}"
        );
    }
}

/// One account holds both markets: whichever moved last, each pair is found in its own.
#[test]
fn a_pair_is_found_whichever_market_moved_last() {
    for last in ["BTCUSDT", "BTCUSD"] {
        let mut h = ready(PROFILES[4]);
        let market = |symbol: &str, text: String| {
            if symbol == "BTCUSD" {
                text.replace("linear", "inverse")
                    .replace("BTCUSDT", "BTCUSD")
                    .replace("\"sl\"", "\"sl-inverse\"")
                    .replace("\"tp\"", "\"tp-inverse\"")
            } else {
                text
            }
        };
        let other = if last == "BTCUSD" {
            "BTCUSDT"
        } else {
            "BTCUSD"
        };
        for symbol in [other, last] {
            for text in [
                r#"{"topic":"position","data":[{"category":"linear","symbol":"BTCUSDT","side":"Buy","size":"20","avgPrice":"100","markPrice":"100","leverage":"10","unrealisedPnl":"0","positionIdx":0}]}"#.to_owned(),
                format!(
                    r#"{{"topic":"order","data":[{},{}]}}"#,
                    row("sl", "PartialStopLoss", "7", "1000"),
                    row("tp", "PartialTakeProfit", "7", "1000")
                ),
            ] {
                h.message("/v5/private", &market(symbol, text));
            }
        }
        cancel(&mut h, &["tp"]);
        let added = h.take(STOP_ADDED);
        assert!(
            body(&added).contains(r#""symbol":"BTCUSDT""#),
            "{last} last"
        );
        h.reply(added.id, 200, OK);
        assert!(
            body(&cancels(&mut h)).contains(r#""orderId":"tp""#),
            "{last} last"
        );
    }
}
