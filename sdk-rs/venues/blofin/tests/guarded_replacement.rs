// Rule 5 (Sam, 2026-11-20): display pins move; outcome and no-resend assertions stay.
//! Stop edits BloFin cannot make in place (a leg of a partly filled entry): the
//! cancel is re-checked when it is finally sent, and a refused replacement puts
//! the original entry and its legs back once.
#[allow(dead_code)]
mod support;
use safe_cex_engine::error::Protection;
use safe_cex_engine::{Action, Command, Event, Notice, Outcome};
use support::*;

fn failure(h: &Harness) -> Option<safe_cex_engine::VenueError> {
    h.actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { error, .. }) => Some(error.clone()),
        _ => None,
    })
}
fn body(r: &safe_cex_engine::HttpRequest) -> serde_json::Value {
    serde_json::from_str(r.body.as_deref().unwrap()).unwrap()
}
fn writes(h: &Harness) -> Vec<String> {
    h.pending
        .iter()
        .filter(|r| r.method == safe_cex_engine::Method::Post)
        .map(|r| r.url.clone())
        .collect()
}

/// A buy limit entry 4/10 filled, carrying TP 65000 and SL 55000.
fn partly_filled(h: &mut Harness) {
    partly_filled_with(h, r#""tpTriggerPrice":"65000","slTriggerPrice":"55000""#);
}
/// The same entry with `legs` as its row's TP/SL fields.
fn partly_filled_with(h: &mut Harness, legs: &str) {
    h.modes();
    h.reply("account/positions", r#"{"code":"0","data":[]}"#);
    h.reply(
        "balances",
        r#"{"code":"0","data":[{"balance":"1000","available":"1000","frozen":"0"}]}"#,
    );
    h.reply("orders-pending",&format!(r#"{{"code":"0","data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"4","price":"60000","state":"partially_filled",{legs}}}]}}"#));
    for path in [
        "orders-pending",
        "orders-tpsl-pending",
        "orders-algo-pending",
    ] {
        h.reply(path, r#"{"code":"0","data":[]}"#);
    }
    h.e.store_mut().update_ticker("BTCUSDT", |t| {
        t.mark = 60010.0;
        t.last = 60005.0;
        t.index = 60000.0;
    });
}
/// Edits the stop to `price`; the cancel is planned but not yet sent.
fn edit_stop(h: &mut Harness, price: f64) {
    h.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: "12__stop_loss".into(),
            price: Some(price),
            amount: None,
        }),
    );
}
/// The cancel lands and the entry reads as cancelled: the replacement is next.
fn to_replacement(h: &mut Harness) -> safe_cex_engine::HttpRequest {
    h.collect();
    h.reply(
        "cancel-batch-orders",
        r#"{"code":"0","data":[{"orderId":"12","code":"0","msg":null}]}"#,
    );
    let timer = h
        .actions
        .iter()
        .rev()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == h.now + 350.0 => Some(*timer),
            _ => None,
        })
        .unwrap();
    let at = h.now + 350.0;
    h.handle(at, Event::TimerFired { timer });
    h.collect();
    h.reply("order-detail", r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","state":"canceled","filledSize":"4"}}"#);
    h.take("batch-orders")
}
const REFUSED: &str = r#"{"code":"1","msg":"All operations failed","data":[{"orderId":"0","code":"102014","msg":"trigger refused"}]}"#;

#[test]
fn a_refused_replacement_puts_the_original_entry_and_legs_back_once() {
    let mut h = Harness::new();
    partly_filled(&mut h);
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    assert_eq!(
        body(&replacement)[0]["attachAlgoOrders"][0]["slTriggerPrice"],
        "56000"
    );
    h.respond_batch(replacement, REFUSED);
    let restore = h.take("batch-orders");
    let p = body(&restore);
    assert_eq!(p[0]["side"], "buy");
    assert_eq!(p[0]["orderType"], "limit");
    assert_eq!(p[0]["price"], "60000");
    assert_eq!(
        p[0]["size"], "6",
        "the unfilled remainder, as before the edit"
    );
    assert_eq!(p[0]["tpTriggerPrice"], "65000");
    assert_eq!(
        p[0]["slTriggerPrice"], "55000",
        "the original stop, not the edit"
    );
    let client = p[0]["clientOrderId"].as_str().unwrap();
    h.respond(
        restore,
        &format!(r#"{{"code":"0","data":[{{"orderId":"13","clientOrderId":"{client}","code":"0","msg":null}}]}}"#),
    );
    let error = failure(&h).expect("the edit did not happen");
    assert!(
        error.message.contains("is unchanged") && error.message.contains("put back"),
        "{}",
        error.message
    );
    assert_eq!(error.protection, Some(Protection::Restored));
    assert!(writes(&h).is_empty(), "one put-back only: {:?}", writes(&h));
}

#[test]
fn a_refused_put_back_is_typed_unprotected_and_never_retried() {
    let mut h = Harness::new();
    partly_filled(&mut h);
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    h.respond_batch(replacement, REFUSED);
    let restore = h.take("batch-orders");
    h.respond_batch(restore, REFUSED);
    let error = failure(&h).expect("nothing stands");
    assert_eq!(error.protection, Some(Protection::Unprotected));
    assert!(writes(&h).is_empty(), "{:?}", writes(&h));
}

const RATE_LIMITED: &str = r#"{"code":"429","msg":"Too Many Requests"}"#;

#[test]
fn documented_http400_replacement_refusal_puts_the_original_back_once() {
    let mut h = Harness::new();
    partly_filled(&mut h);
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    h.respond_status(
        replacement,
        400,
        r#"{"code":"102014","msg":"trigger refused","data":[]}"#,
    );
    let restore = h.take("batch-orders");
    assert_eq!(body(&restore)[0]["size"], "6");
    assert_eq!(body(&restore)[0]["slTriggerPrice"], "55000");
    h.respond_batch(
        restore,
        r#"{"code":"0","data":[{"orderId":"13","code":"0"}]}"#,
    );
    assert_eq!(failure(&h).unwrap().protection, Some(Protection::Restored));
    assert!(writes(&h).is_empty());
}

#[test]
fn unproven_http400_replacement_never_claims_unprotected_or_puts_back() {
    for response in [
        r#"{"code":"103013","msg":"internal failure","data":[]}"#,
        r#"{"code":"","msg":"internal failure","data":[]}"#,
        r#"{"code":"999999","msg":"internal failure","data":[]}"#,
        "Bad Request",
    ] {
        let mut h = Harness::new();
        partly_filled(&mut h);
        edit_stop(&mut h, 56000.0);
        let replacement = to_replacement(&mut h);
        h.respond_status(replacement, 400, response);
        assert_unknown_stop(&h);
    }
}

/// A 429 may have placed the order, so it is unknown, never Unprotected.
fn assert_unknown_stop(h: &Harness) {
    let error = failure(h).expect("the edit did not finish");
    assert!(
        error
            .message
            .contains("wasn’t confirmed. Check your open orders")
            || error.message
                == "The exchange reply didn’t confirm this change. Check your open orders before trying again.",
        "{}",
        error.message
    );
    assert!(
        !error.message.contains("refused")
            || error
                .message
                .contains("restoring the original wasn’t confirmed"),
        "{}",
        error.message
    );
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.protection, None);
    assert!(writes(h).is_empty(), "{:?}", writes(h));
}

#[test]
fn a_rate_limited_put_back_is_unknown_not_unprotected() {
    let mut h = Harness::new();
    partly_filled(&mut h);
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    h.respond_batch(replacement, REFUSED);
    let restore = h.take("batch-orders");
    h.respond_status(restore, 429, RATE_LIMITED);
    assert_unknown_stop(&h);
}

#[test]
fn a_rate_limited_replacement_is_unknown_and_never_put_back() {
    let mut h = Harness::new();
    partly_filled(&mut h);
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    h.respond_status(replacement, 429, RATE_LIMITED);
    assert_unknown_stop(&h);
}

#[test]
fn a_put_back_keeps_each_legs_trigger_reference() {
    for (legs, tp, sl) in [
        (
            r#""tpTriggerPrice":"65000","tpTriggerPriceType":"mark","slTriggerPrice":"55000","slTriggerPriceType":"index""#,
            "mark",
            "index",
        ),
        (
            r#""attachAlgoOrders":[{"tpTriggerPrice":"65000","tpTriggerPriceType":"index","slTriggerPrice":"55000","slTriggerPriceType":"mark"}]"#,
            "index",
            "mark",
        ),
        // An untyped row is BloFin's default, sent explicitly.
        (
            r#""tpTriggerPrice":"65000","slTriggerPrice":"55000""#,
            "last",
            "last",
        ),
    ] {
        for leg in ["12__stop_loss", "12__take_profit"] {
            let mut h = Harness::new();
            partly_filled_with(&mut h, legs);
            h.handle(
                1.0,
                Event::Command(Command::AmendOrder {
                    command: 7,
                    id: leg.into(),
                    price: Some(if leg.ends_with("loss") {
                        56000.0
                    } else {
                        66000.0
                    }),
                    amount: None,
                }),
            );
            let replacement = to_replacement(&mut h);
            h.respond_batch(replacement, REFUSED);
            let restore = body(&h.take("batch-orders"));
            for p in [&restore[0], &restore[0]["attachAlgoOrders"][0]] {
                assert_eq!(p["tpTriggerPrice"], "65000", "{leg}: {restore}");
                assert_eq!(p["slTriggerPrice"], "55000", "{leg}: {restore}");
                assert_eq!(p["tpTriggerPriceType"], tp, "{leg}: {restore}");
                assert_eq!(p["slTriggerPriceType"], sl, "{leg}: {restore}");
            }
        }
    }
}

/// A partly filled entry first seen on the stream with its stop on mark; the refresh that
/// stream row schedules reads the stop untyped, so the synthetic legs it creates carry mark.
fn carried_mark_stop(h: &mut Harness) -> f64 {
    let entry = |legs: &str| {
        format!(
            r#"{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"4","price":"60000","state":"partially_filled",{legs}}}"#
        )
    };
    let typed = r#""tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"last","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"mark""#;
    let untyped = r#""tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1""#;
    h.open_private();
    h.seed();
    h.ws(&format!(
        r#"{{"arg":{{"channel":"orders"}},"data":[{}]}}"#,
        entry(typed)
    ));
    let (timer, at) = h
        .actions
        .iter()
        .rev()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms > h.now => Some((*timer, *at_ms)),
            _ => None,
        })
        .expect("the stream schedules its own refresh");
    h.handle(at, Event::TimerFired { timer });
    h.collect();
    h.reply(
        "orders-pending",
        &format!(r#"{{"code":"0","data":[{}]}}"#, entry(untyped)),
    );
    for path in [
        "orders-pending",
        "orders-tpsl-pending",
        "orders-algo-pending",
    ] {
        while h.pending.iter().any(|r| r.url.contains(path)) {
            h.reply(path, r#"{"code":"0","data":[]}"#);
        }
    }
    assert_eq!(
        h.e.store()
            .order("12__stop_loss")
            .and_then(|o| o.extra.clone())
            .unwrap()
            .sl_trigger_type,
        Some(safe_cex_engine::model::StopTriggerType::MarkPrice),
        "the refresh keeps the reported mark"
    );
    h.requests.clear();
    at + 1.0
}
fn set_prices(h: &mut Harness, mark: f64, last: f64) {
    h.e.store_mut().update_ticker("BTCUSDT", |t| {
        t.mark = mark;
        t.last = last;
        t.index = mark;
    });
}
fn move_stop_without_send(h: &mut Harness, at: f64) {
    h.handle(
        at,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: "12__stop_loss".into(),
            price: Some(56000.0),
            amount: None,
        }),
    );
}
fn nothing_cancelled(h: &Harness) {
    assert!(
        !h.requests
            .iter()
            .any(|(m, _)| *m == safe_cex_engine::Method::Post)
            && !h.pending.iter().any(|r| r.url.contains("cancel")),
        "{:?}",
        h.requests
    );
}

/// A stop whose own row omitted its source keeps master's cancellation decision: the move
/// is checked against last too, so a carried mark never authorises a cancel master refused
/// (Codex r4). Here mark clears 56000 but last does not: nothing is sent.
#[test]
fn a_carried_source_never_authorises_a_cancel_master_refused() {
    let mut h = Harness::new();
    let at = carried_mark_stop(&mut h);
    set_prices(&mut h, 56001.0, 55999.0);
    move_stop_without_send(&mut h, at);
    h.collect();
    nothing_cancelled(&h);
    let error = failure(&h).expect("the move is refused");
    assert!(error.message.contains("last price"), "{}", error.message);
}

/// The planning check alone refuses a carried move last does not clear: a last that clears
/// before the cancel is released does not revive the edit (Codex r5).
#[test]
fn a_carried_move_refused_at_planning_stays_refused() {
    let mut h = Harness::new();
    let at = carried_mark_stop(&mut h);
    set_prices(&mut h, 56001.0, 55999.0);
    move_stop_without_send(&mut h, at);
    set_prices(&mut h, 56001.0, 56010.0);
    h.collect();
    nothing_cancelled(&h);
    assert!(failure(&h).is_some_and(|e| e.message.contains("last price")));
}

/// The final claim alone catches a last that falls through the carried move after planning.
#[test]
fn a_carried_move_whose_last_crosses_before_the_send_cancels_nothing() {
    let mut h = Harness::new();
    let at = carried_mark_stop(&mut h);
    set_prices(&mut h, 56010.0, 56010.0);
    move_stop_without_send(&mut h, at);
    set_prices(&mut h, 56010.0, 55990.0);
    h.collect();
    nothing_cancelled(&h);
    let error = failure(&h).expect("the move is refused at the send");
    assert!(error.message.contains("last price"), "{}", error.message);
    assert_eq!(error.outcome, Some(Outcome::NotSent));
}

/// The guard checks the reference the replacement sends. An untyped synthetic stop whose
/// entry later reported mark is replaced on mark: a crossed mark refuses the move even
/// though the leg's own copy (last) clears (Codex r5).
#[test]
fn the_guard_checks_the_reference_the_replacement_sends() {
    let mut h = Harness::new();
    partly_filled_with(
        &mut h,
        r#""tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1""#,
    );
    h.open_private();
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"4","price":"60000","state":"partially_filled","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"mark"}]}"#);
    h.requests.clear();
    set_prices(&mut h, 55990.0, 56010.0);
    move_stop_without_send(&mut h, 1.0);
    h.collect();
    nothing_cancelled(&h);
    let error = failure(&h).expect("the move is refused");
    assert!(error.message.contains("mark price"), "{}", error.message);
}

/// A mark the entry carried over a row that omitted it also clears last for the leg the
/// replacement builds from it, though the leg's own copy is a reported, uncarried mark.
#[test]
fn an_entry_carried_mark_keeps_masters_veto_for_its_leg() {
    let mut h = Harness::new();
    partly_filled_with(
        &mut h,
        r#""tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"mark""#,
    );
    h.open_private();
    let entry = |sl_type: &str| {
        format!(
            r#"{{"arg":{{"channel":"orders"}},"data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"4","price":"60000","state":"partially_filled","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1"{sl_type}}}]}}"#
        )
    };
    h.ws(&entry(r#","slTriggerPriceType":"mark""#));
    h.ws(&entry(""));
    h.requests.clear();
    set_prices(&mut h, 56001.0, 55999.0);
    move_stop_without_send(&mut h, 1.0);
    h.collect();
    nothing_cancelled(&h);
    let error = failure(&h).expect("the move is refused");
    assert!(error.message.contains("last price"), "{}", error.message);
}

/// The entry's stream row for a partly filled entry; `legs` are its TP/SL fields.
fn entry_frame(legs: &str) -> String {
    format!(
        r#"{{"arg":{{"channel":"orders"}},"data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"4","price":"60000","state":"partially_filled",{legs}}}]}}"#
    )
}
const LEGS: &str =
    r#""tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1""#;
fn refused_against(h: &Harness, label: &str) {
    nothing_cancelled(h);
    let error = failure(h).expect("the move is refused");
    assert!(error.message.contains(label), "{}", error.message);
}

/// The guard keeps master's own reference beside the sent one (Codex r6): an untyped leg
/// whose entry later reported mark still refuses where its own last has crossed.
#[test]
fn an_untyped_leg_keeps_masters_last_veto_beside_the_sent_mark() {
    let mut h = Harness::new();
    partly_filled_with(&mut h, LEGS);
    h.open_private();
    h.ws(&entry_frame(&format!(
        r#"{LEGS},"slTriggerPriceType":"mark""#
    )));
    h.requests.clear();
    set_prices(&mut h, 56010.0, 55990.0);
    move_stop_without_send(&mut h, 1.0);
    h.collect();
    refused_against(&h, "last price");
}

/// A reported mark stop whose entry's next frame omits the leg is replaced on last, yet
/// master's mark veto still holds (Codex r6).
#[test]
fn a_leg_its_entry_omits_keeps_masters_mark_veto() {
    let mut h = Harness::new();
    partly_filled_with(&mut h, &format!(r#"{LEGS},"slTriggerPriceType":"mark""#));
    h.open_private();
    h.ws(&entry_frame(
        r#""tpTriggerPrice":"65000","tpOrderPrice":"-1""#,
    ));
    assert!(
        h.e.store().order("12__stop_loss").is_some(),
        "the leg is still held"
    );
    h.requests.clear();
    set_prices(&mut h, 55990.0, 56010.0);
    move_stop_without_send(&mut h, 1.0);
    h.collect();
    refused_against(&h, "mark price");
}

/// A reported mark stop whose entry then reports last and omits it again is replaced on
/// the carried last, yet master's mark veto still holds (Codex r6).
#[test]
fn a_leg_whose_entry_carries_last_keeps_masters_mark_veto() {
    let mut h = Harness::new();
    partly_filled_with(&mut h, &format!(r#"{LEGS},"slTriggerPriceType":"mark""#));
    h.open_private();
    h.ws(&entry_frame(&format!(
        r#"{LEGS},"slTriggerPriceType":"last""#
    )));
    h.ws(&entry_frame(LEGS));
    h.requests.clear();
    set_prices(&mut h, 55990.0, 56010.0);
    move_stop_without_send(&mut h, 1.0);
    h.collect();
    refused_against(&h, "mark price");
}

/// Edits `leg` of the partly filled entry and returns the replacement's one order.
fn edited_leg(h: &mut Harness, leg: &str) -> serde_json::Value {
    h.requests.clear();
    let stop = leg == "12__stop_loss";
    h.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: leg.into(),
            price: Some(if stop { 56000.0 } else { 66000.0 }),
            amount: None,
        }),
    );
    let sent = body(&to_replacement(h));
    assert_eq!(sent.as_array().map(Vec::len), Some(1), "{sent}");
    let p = sent[0].clone();
    assert_eq!(
        p["attachAlgoOrders"][0]["slTriggerPriceType"], p["slTriggerPriceType"],
        "{p}"
    );
    assert_eq!(
        p["tpTriggerPrice"],
        if stop { "65000" } else { "66000" },
        "{p}"
    );
    p
}

/// TEAL-868: the snapshot's untyped legs keep their own copy, but the entry's stream then
/// reported the sibling's source and carried it over a row that omitted it.
#[test]
fn a_sibling_goes_back_on_the_source_its_entry_reported() {
    for (field, sibling, edited) in [
        (
            "slTriggerPriceType",
            "slTriggerPriceType",
            "12__take_profit",
        ),
        ("tpTriggerPriceType", "tpTriggerPriceType", "12__stop_loss"),
    ] {
        let mut h = Harness::new();
        partly_filled_with(&mut h, LEGS);
        h.open_private();
        h.ws(&entry_frame(&format!(r#"{LEGS},"{field}":"mark""#)));
        h.ws(&entry_frame(LEGS));
        let sent = edited_leg(&mut h, edited);
        assert_eq!(sent[sibling], "mark", "{sent}");
        assert_eq!(sent["slOrderPrice"], "-1", "{sent}");
        assert_eq!(sent["tpOrderPrice"], "-1", "{sent}");
    }
}

/// The TEAL-868 table: a sibling the entry's latest row omits keeps its own copy of every
/// field, as on master (the regressions of f23dd99).
#[test]
fn a_sibling_its_entry_omits_keeps_its_own_copy() {
    const TP: &str = r#""tpTriggerPrice":"65000","tpOrderPrice":"-1""#;
    const SL: &str = r#""slTriggerPrice":"55000","slOrderPrice":"-1""#;
    // Mark SL, the next frame omits SL, edit TP.
    let mut h = Harness::new();
    partly_filled_with(&mut h, &format!(r#"{LEGS},"slTriggerPriceType":"mark""#));
    h.open_private();
    h.ws(&entry_frame(TP));
    let sent = edited_leg(&mut h, "12__take_profit");
    assert_eq!(sent["slTriggerPriceType"], "mark", "{sent}");
    assert_eq!(sent["slTriggerPrice"], "55000", "{sent}");
    // Mark TP, the next frame omits TP, edit SL.
    let mut h = Harness::new();
    partly_filled_with(&mut h, &format!(r#"{LEGS},"tpTriggerPriceType":"mark""#));
    h.open_private();
    h.ws(&entry_frame(SL));
    let sent = edited_leg(&mut h, "12__stop_loss");
    assert_eq!(sent["tpTriggerPriceType"], "mark", "{sent}");
    // SL execution price 54900, the next frame omits SL, edit TP.
    let mut h = Harness::new();
    partly_filled_with(
        &mut h,
        r#""tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"54900""#,
    );
    h.open_private();
    h.ws(&entry_frame(TP));
    let sent = edited_leg(&mut h, "12__take_profit");
    assert_eq!(sent["slOrderPrice"], "54900", "{sent}");
    assert_eq!(sent["slTriggerPriceType"], "last", "{sent}");
}

/// Only the trigger source comes from the entry, and only one its latest row knows: the
/// sibling's price and execution price stay master's, and an unknown source stays its own.
#[test]
fn a_sibling_takes_only_a_known_source_from_its_entry() {
    for (frame, source) in [
        // The entry's latest report wins over an older copy.
        (
            r#""slTriggerPrice":"55000","slTriggerPriceType":"last""#,
            "last",
        ),
        (
            r#""slTriggerPrice":"55000","slTriggerPriceType":"index""#,
            "index",
        ),
        // The stop moved elsewhere: a reported source is known, an omitted one is not.
        (
            r#""slTriggerPrice":"54000","slTriggerPriceType":"last""#,
            "last",
        ),
        (r#""slTriggerPrice":"54000""#, "mark"),
        // A source BloFin does not document, or one without its leg, says nothing.
        (
            r#""slTriggerPrice":"55000","slTriggerPriceType":"other""#,
            "mark",
        ),
        (r#""slTriggerPriceType":"last""#, "mark"),
    ] {
        let mut h = Harness::new();
        partly_filled_with(
            &mut h,
            r#""tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"54900","slTriggerPriceType":"mark""#,
        );
        h.open_private();
        h.ws(&entry_frame(&format!(
            r#""tpTriggerPrice":"65000","tpOrderPrice":"-1",{frame}"#
        )));
        let sent = edited_leg(&mut h, "12__take_profit");
        assert_eq!(sent["slTriggerPriceType"], source, "{frame}: {sent}");
        assert_eq!(sent["slTriggerPrice"], "55000", "{frame}: {sent}");
        assert_eq!(sent["slOrderPrice"], "54900", "{frame}: {sent}");
    }
}

/// An entry row naming another caller says nothing about the leg the snapshot listed.
#[test]
fn a_sibling_takes_no_source_from_another_callers_entry() {
    for (caller, source) in [("mine", "mark"), ("other", "last")] {
        let mut h = Harness::new();
        partly_filled_with(&mut h, &format!(r#"{LEGS},"clientOrderId":"mine""#));
        h.open_private();
        h.ws(&entry_frame(&format!(
            r#"{LEGS},"slTriggerPriceType":"mark","clientOrderId":"{caller}""#
        )));
        let sent = edited_leg(&mut h, "12__take_profit");
        assert_eq!(sent["slTriggerPriceType"], source, "{caller}: {sent}");
    }
}

/// A leg whose own copy was carried reads as master's last, not as the carried mark: once
/// its entry reports last, a crossed mark does not refuse a move last clears.
#[test]
fn a_carried_leg_copy_reads_as_masters_last() {
    let mut h = Harness::new();
    let at = carried_mark_stop(&mut h);
    h.ws(&entry_frame(&format!(
        r#"{LEGS},"slTriggerPriceType":"last""#
    )));
    h.requests.clear();
    set_prices(&mut h, 55990.0, 56010.0);
    move_stop_without_send(&mut h, at);
    h.collect();
    assert!(
        h.pending
            .iter()
            .any(|r| r.url.contains("cancel-batch-orders")),
        "{:?} {:?}",
        h.pending.iter().map(|r| &r.url).collect::<Vec<_>>(),
        failure(&h).map(|e| e.message)
    );
}

#[test]
fn a_bracket_leg_size_edit_is_refused_before_any_write() {
    for leg in ["12__stop_loss", "12__take_profit"] {
        let mut h = Harness::new();
        partly_filled(&mut h);
        h.handle(
            1.0,
            Event::Command(Command::AmendOrder {
                command: 7,
                id: leg.into(),
                price: Some(56000.0),
                amount: Some(3.0),
            }),
        );
        h.collect();
        let error = failure(&h).expect("refused");
        assert_eq!(
            error.message, "BloFin attached stop size follows its entry",
            "{leg}"
        );
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{leg}");
        assert_eq!(error.protection, None, "{leg}");
        assert!(
            !h.pending
                .iter()
                .any(|r| r.method != safe_cex_engine::Method::Get),
            "{leg}: no write: {:?}",
            h.pending.iter().map(|r| &r.url).collect::<Vec<_>>()
        );
        assert!(h.e.store().order(leg).is_some(), "{leg}: untouched");
    }
}

#[test]
fn an_unknown_replacement_is_never_doubled() {
    let mut h = Harness::new();
    partly_filled(&mut h);
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    h.respond(replacement, r#"{"code":"103013","msg":"Internal error; unable to process your request. Please try again.","data":null}"#);
    let error = failure(&h).expect("unknown");
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.protection, None);
    assert!(
        writes(&h).is_empty(),
        "no put-back over an unknown: {:?}",
        writes(&h)
    );
}

#[test]
fn a_stale_crossed_or_changed_entry_at_the_final_send_cancels_nothing() {
    for case in ["stale", "crossed", "filled"] {
        let mut h = Harness::new();
        partly_filled(&mut h);
        edit_stop(&mut h, 56000.0);
        match case {
            "stale" => h.collect_at(1.0 + 6_000.0),
            "crossed" => {
                // The last price fell through the new stop before the cancel left.
                h.e.store_mut()
                    .update_ticker("BTCUSDT", |t| t.last = 55900.0);
                h.collect();
            }
            _ => {
                h.e.store_mut().update_order("12", |o| o.filled = 5.0);
                h.collect();
            }
        }
        assert!(
            !h.pending.iter().any(|r| r.url.contains("cancel")),
            "{case}: {:?}",
            h.pending.iter().map(|r| &r.url).collect::<Vec<_>>()
        );
        let error = failure(&h).expect(case);
        assert!(
            error.message.contains("was not changed"),
            "{case}: {}",
            error.message
        );
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{case}");
    }
}

#[test]
fn a_cancel_of_the_stop_while_it_is_replaced_is_refused_visibly() {
    let mut h = Harness::new();
    partly_filled(&mut h);
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    h.handle(
        h.now,
        Event::Command(Command::CancelOrders {
            command: 8,
            ids: vec!["12__stop_loss".into()],
        }),
    );
    h.collect();
    assert!(
        h.failures
            .iter()
            .any(|e| e.message.contains("already in flight")),
        "the cancel waits out the edit, visibly"
    );
    h.respond_batch(replacement, REFUSED);
    assert_eq!(
        h.pending
            .iter()
            .filter(|r| r.url.ends_with("/batch-orders"))
            .count(),
        1,
        "one put-back"
    );
}

#[test]
fn a_later_cancel_of_the_original_follows_it_to_the_put_back_entry() {
    let mut h = Harness::new();
    partly_filled(&mut h);
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    h.respond_batch(replacement, REFUSED);
    let restore = h.take("batch-orders");
    let client = body(&restore)[0]["clientOrderId"]
        .as_str()
        .unwrap()
        .to_owned();
    h.respond(
        restore,
        &format!(r#"{{"code":"0","data":[{{"orderId":"13","clientOrderId":"{client}","code":"0","msg":null}}]}}"#),
    );
    // A screen still showing the original cancels it by its old id.
    h.handle(
        h.now,
        Event::Command(Command::CancelOrders {
            command: 8,
            ids: vec!["12__stop_loss".into()],
        }),
    );
    h.collect();
    let cancel = h.take("cancel-batch-orders");
    assert!(
        cancel.body.as_deref().unwrap().contains("\"13\""),
        "{:?}",
        cancel.body
    );
}

/// A put-back the engine seals on a 408 or 5xx says its outcome is unknown,
/// never the replacement's refusal and never to re-place a second stop.
#[test]
fn a_put_back_sealed_on_a_5xx_says_its_outcome_is_unknown() {
    for status in [408, 503] {
        let mut h = Harness::new();
        partly_filled(&mut h);
        edit_stop(&mut h, 56000.0);
        let replacement = to_replacement(&mut h);
        h.respond_batch(replacement, REFUSED);
        let restore = h.take("batch-orders");
        h.respond_status(restore, status, "");
        let error = failure(&h).expect("the engine seals the Plan");
        assert!(
            error.message.contains("confirm")
                && error
                    .message
                    .replace("Check your open orders", "Check Open Orders")
                    .contains("Check Open Orders")
                && !error.message.contains("trigger refused"),
            "{status}: {}",
            error.message
        );
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{status}");
        assert_eq!(error.protection, None, "{status}");
        assert!(writes(&h).is_empty(), "{status}: never resent");
    }
}

#[test]
fn engine_ambiguity_bare_429_replacement_stays_unknown_in_journal() {
    let mut h = Harness::new();
    partly_filled(&mut h);
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    h.respond_status(replacement, 429, "{}");
    assert_unknown_stop(&h);
}

#[test]
fn dispatched_ambiguity_protective_cancel_and_replacement_never_restore() {
    for (status, response) in [
        (429, "{}"),
        (429, REFUSED),
        (200, RATE_LIMITED),
        (408, REFUSED),
        (500, REFUSED),
        (503, REFUSED),
    ] {
        for replacement in [false, true] {
            let mut h = Harness::new();
            partly_filled(&mut h);
            edit_stop(&mut h, 56000.0);
            let request = if replacement {
                to_replacement(&mut h)
            } else {
                h.collect();
                h.take("cancel-batch-orders")
            };
            h.respond_status(request, status, response);
            let error = failure(&h).expect("one terminal failure");
            assert_eq!(
                error.outcome,
                Some(Outcome::Unknown),
                "{status}: {response}"
            );
            assert_eq!(error.protection, None);
            assert!(
                error.message.to_lowercase().contains("confirm"),
                "{error:?}"
            );
            assert!(
                error
                    .message
                    .replace("Check your open orders", "Check Open Orders")
                    .contains("Check Open Orders"),
                "{error:?}"
            );
            assert!(!error.message.contains("refused"), "{error:?}");
            assert!(!error.message.contains("position has no stop"), "{error:?}");
            assert!(writes(&h).is_empty(), "no resend, replacement or put-back");
        }
    }
}

#[test]
fn dispatched_ambiguity_native_rate_row_cannot_authorize_put_back() {
    let mut h = Harness::new();
    partly_filled(&mut h);
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    h.respond_batch(replacement, r#"{"code":"1","msg":"All operations failed","data":[{"orderId":"0","code":"429","msg":"Too Many Requests"}]}"#);
    assert!(
        writes(&h).is_empty(),
        "a native rate row must never release a put-back"
    );
    assert_unknown_stop(&h);
    let error = failure(&h).unwrap();
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::RateLimited));
    assert_eq!(error.venue_code.as_deref(), Some("429"));
    assert_eq!(error.venue_message.as_deref(), Some("Too Many Requests"));
}

#[test]
fn unknown_native_replacement_rows_never_authorize_put_back() {
    for (code, message) in [
        ("103013", "internal failure"),
        ("150003", "clientId already exist"),
        ("987654", "unlisted failure"),
    ] {
        let mut h = Harness::new();
        partly_filled(&mut h);
        edit_stop(&mut h, 56000.0);
        let replacement = to_replacement(&mut h);
        let response = serde_json::json!({
            "code": "1", "msg": "All operations failed",
            "data": [{"orderId": "0", "code": code, "msg": message}],
        });
        h.respond_batch(replacement, &response.to_string());
        assert!(
            writes(&h).is_empty(),
            "{code}: never put back an unknown replacement"
        );
        assert_unknown_stop(&h);
        let error = failure(&h).unwrap();
        assert_eq!(error.venue_code.as_deref(), Some(code));
        assert_eq!(error.venue_message.as_deref(), Some(message));
    }
}

fn assert_unproven_replacement_never_puts_back(row: serde_json::Value) {
    let mut h = Harness::new();
    partly_filled(&mut h);
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    let response = serde_json::json!({
        "code": "1", "msg": "All operations failed", "data": [row],
    });
    h.respond_batch(replacement, &response.to_string());
    assert!(
        writes(&h).is_empty(),
        "unproven replacement must never authorize put-back"
    );
    assert_unknown_stop(&h);
}

#[test]
fn missing_replacement_row_code_never_authorizes_put_back() {
    assert_unproven_replacement_never_puts_back(serde_json::json!({
        "orderId": "0", "msg": "internal failure",
    }));
}

#[test]
fn contradictory_success_row_never_authorizes_put_back() {
    assert_unproven_replacement_never_puts_back(serde_json::json!({
        "orderId": "0", "code": "0", "msg": "Order placed",
    }));
}

#[test]
fn wire_none_placed_row_never_authorizes_put_back() {
    assert_unproven_replacement_never_puts_back(serde_json::json!({
        "orderId": "0", "code": "none-placed", "msg": "unlisted wire failure",
    }));
}

#[test]
fn wire_none_placed_envelope_never_authorizes_put_back() {
    let mut h = Harness::new();
    partly_filled(&mut h);
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    h.respond(
        replacement,
        r#"{"code":"none-placed","msg":"unlisted wire failure","data":[]}"#,
    );
    assert!(writes(&h).is_empty(), "wire text cannot prove a refusal");
    assert_unknown_stop(&h);
}

#[test]
fn partially_accepted_split_replacement_never_puts_back_the_old_remainder() {
    use safe_cex_engine::write_plan::{AppliedEffect, ElementResult};
    let instruments = INSTRUMENT
        .replace("\"minSize\":\"0.1\"", "\"minSize\":\"1\"")
        .replace("\"lotSize\":\"0.1\"", "\"lotSize\":\"1\"")
        .replace("\"maxLimitSize\":\"1000\"", "\"maxLimitSize\":\"20\"")
        .replace("\"maxMarketSize\":\"500\"", "\"maxMarketSize\":\"5\"");
    let mut h = Harness::with_instruments(&instruments);
    partly_filled(&mut h);
    h.requests.clear();
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    let rows = body(&replacement);
    // TS:2199-2220 rounds (6 - 1) / 2 to 3 and appends remainder 1.
    assert_eq!(rows.as_array().unwrap().len(), 3);
    assert_eq!(rows[0]["size"], "3");
    assert_eq!(rows[1]["size"], "3");
    assert_eq!(rows[2]["size"], "1");
    h.respond_batch(replacement, r#"{"code":"2","data":[{"orderId":"100","code":"0"},{"orderId":"0","code":"103003","msg":"refused"},{"orderId":"0","code":"103003","msg":"refused"}]}"#);
    let error = failure(&h).expect("partial replacement");
    let outcomes = error.elements.as_ref().expect("all replacement effects");
    assert_eq!(outcomes.len(), 7);
    assert!(
        outcomes[4..]
            .iter()
            .all(|row| matches!(row.result, ElementResult::NotSent { error: None }))
    );
    assert_eq!(
        outcomes[0].result,
        ElementResult::Applied {
            effect: AppliedEffect::Cancel,
            target_order_id: Some("12".into()),
            position_key: None,
        }
    );
    assert_eq!(
        outcomes[1].result,
        ElementResult::Placed {
            order_ids: vec!["100".into()]
        }
    );
    assert!(
        matches!(&outcomes[2].result, ElementResult::NotSent { error: Some(error) } if error.outcome == Some(Outcome::Rejected))
    );
    assert!(
        matches!(&outcomes[3].result, ElementResult::NotSent { error: Some(error) } if error.outcome == Some(Outcome::Rejected))
    );
    assert_eq!(
        error.partial.as_ref().expect("accepted lot").order_ids,
        ["100"]
    );
    assert_eq!(error.protection, None);
    assert_eq!(
        h.requests
            .iter()
            .filter(|(method, _)| *method == safe_cex_engine::Method::Post)
            .count(),
        2,
        "one cancel and one replacement; no put-back"
    );
    assert!(writes(&h).is_empty());
}
