//! TEAL-19 (c), TEAL-180: Backpack places a limit entry's TP/SL as standalone
//! reduce-only trigger orders, so cancelling an unfilled entry also cancels its
//! legs. A partly filled entry keeps them.
mod support;
use safe_cex_engine::{Action, Command, Event, HttpRequest, Method, Notice, Outcome};
use support::managed::*;

const TAG: u32 = 0xF5 << 24;
const STEM: u32 = 12_345 << 3;
const ENTRY: u32 = TAG | STEM | 1;
const STOP: u32 = TAG | STEM | 4;
const TAKE: u32 = TAG | STEM | 5;

fn entry_row(client: Option<u32>, filled: &str) -> String {
    let client = client.map_or("null".to_owned(), |id| id.to_string());
    format!(
        r#"{{"id":"100","clientId":{client},"symbol":"SOL_USDC_PERP","side":"Bid","orderType":"Limit","price":"140","quantity":"1","executedQuantity":"{filled}","timeInForce":"GTC","status":"New","createdAt":1000}}"#
    )
}
fn leg_row(id: &str, client: u32, price: &str, status: &str) -> String {
    format!(
        r#"{{"id":"{id}","clientId":{client},"symbol":"SOL_USDC_PERP","side":"Ask","orderType":"Market","triggerPrice":"{price}","triggerQuantity":"1","executedQuantity":"0","reduceOnly":true,"timeInForce":"GTC","status":"{status}","createdAt":1000}}"#
    )
}
/// A linked bracket in the store: entry `100`, stop-loss `101`, take-profit `102`.
fn bracket(filled: &str) -> Driver {
    let (e, _) = ready_orders(&format!(
        "[{},{},{}]",
        entry_row(Some(ENTRY), filled),
        leg_row("101", STOP, "130", "TriggerPending"),
        leg_row("102", TAKE, "150", "TriggerPending"),
    ));
    e
}
fn cancel(e: &mut Driver, ids: &[&str]) {
    e.handle(
        2000.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: ids.iter().map(|id| (*id).to_owned()).collect(),
        }),
    );
}
fn place(e: &mut Driver, orders: &str) {
    e.handle(
        2000.0,
        Event::Command(Command::PlaceOrders {
            command: 3,
            orders: serde_json::from_str(orders).unwrap(),
        }),
    );
}
fn next(e: &mut Driver) -> HttpRequest {
    let mut out = requests(e);
    assert_eq!(out.len(), 1, "one call at a time: {out:?}");
    out.pop().unwrap()
}
fn idle(e: &mut Driver) -> Vec<Action> {
    let out = actions(e);
    assert!(
        !out.iter().any(|a| matches!(a, Action::Http(_))),
        "no further call expected"
    );
    out
}
fn finished(out: &[Action]) -> Result<String, safe_cex_engine::VenueError> {
    out.iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandDone { command: 7, result }) => Some(Ok(result.clone())),
            Action::Notice(Notice::CommandFailed { command: 7, error }) => Some(Err(error.clone())),
            _ => None,
        })
        .expect("command finished")
}
fn cancel_reply(id: &str, client: u32, status: &str, filled: &str) -> String {
    format!(
        r#"{{"id":"{id}","clientId":{client},"symbol":"SOL_USDC_PERP","side":"Bid","orderType":"Limit","price":"140","quantity":"1","executedQuantity":"{filled}","status":"{status}","createdAt":1000}}"#
    )
}
fn is_cancel(r: &HttpRequest, id: &str) -> bool {
    r.method == Method::Delete
        && r.url.ends_with("/api/v1/order")
        && r.body
            .as_deref()
            .is_some_and(|b| b.contains(&format!(r#""orderId":"{id}""#)))
}
fn is_leg_read(r: &HttpRequest, client: u32) -> bool {
    r.method == Method::Get
        && r.url.contains("/api/v1/order?")
        && r.url.contains(&format!("clientId={client}"))
        && r.url.contains("symbol=SOL_USDC_PERP")
}
/// Entry cancelled unfilled, then each leg read and cancelled.
fn through_legs(e: &mut Driver) {
    let r = next(e);
    assert!(is_cancel(&r, "100"));
    reply(e, &r, 200, &cancel_reply("100", ENTRY, "Cancelled", "0"));
    for (client, id, price) in [(STOP, "101", "130"), (TAKE, "102", "150")] {
        let r = next(e);
        assert!(is_leg_read(&r, client), "{}", r.url);
        reply(e, &r, 200, &leg_row(id, client, price, "TriggerPending"));
        let r = next(e);
        assert!(is_cancel(&r, id), "{:?}", r.body);
        reply(e, &r, 200, &leg_row(id, client, price, "Cancelled"));
    }
}

#[test]
fn a_limit_bracket_shares_one_link_stem_and_other_orders_stay_unlinked() {
    let (mut e, _) = ready();
    place(
        &mut e,
        r#"[{"symbol":"SOL_USDC_PERP","type":"limit","side":"buy","amount":1,"price":140,"takeProfit":150,"stopLoss":130}]"#,
    );
    let client = |r: &HttpRequest| -> u32 {
        let body: serde_json::Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
        body["clientId"].as_u64().expect("linked client ID") as u32
    };
    let entry = next(&mut e);
    let id = client(&entry);
    assert_eq!(id >> 24, 0xF5, "the link namespace");
    assert_eq!(id & 7, 1, "the entry names both legs");
    reply(&mut e, &entry, 200, r#"{"id":"100"}"#);
    let take = next(&mut e);
    assert_eq!(client(&take), (id & !7) | 5);
    reply(&mut e, &take, 200, r#"{"id":"102"}"#);
    let stop = next(&mut e);
    assert_eq!(client(&stop), (id & !7) | 4);
    reply(&mut e, &stop, 200, r#"{"id":"101"}"#);
    actions(&mut e);

    place(
        &mut e,
        r#"[{"symbol":"SOL_USDC_PERP","type":"limit","side":"sell","amount":1,"price":150,"stopLoss":160}]"#,
    );
    let entry = next(&mut e);
    assert_eq!(client(&entry) & 7, 2, "a stop-loss-only entry says so");
    reply(&mut e, &entry, 200, r#"{"id":"200"}"#);
    let stop = next(&mut e);
    assert_eq!(client(&stop), (client(&entry) & !7) | 4);
    reply(&mut e, &stop, 200, r#"{"id":"201"}"#);
    actions(&mut e);

    for orders in [
        r#"[{"symbol":"SOL_USDC_PERP","type":"limit","side":"buy","amount":1,"price":140}]"#,
        r#"[{"symbol":"SOL_USDC_PERP","type":"market","side":"buy","amount":1,"takeProfit":150,"stopLoss":130}]"#,
    ] {
        place(&mut e, orders);
        let r = next(&mut e);
        assert!(
            !r.body.as_deref().unwrap().contains("clientId"),
            "{:?}",
            r.body
        );
        reply(&mut e, &r, 200, r#"{"id":"300"}"#);
        actions(&mut e);
    }
}

#[test]
fn a_caller_client_id_in_the_link_namespace_is_refused_before_any_write() {
    let (mut e, _) = ready();
    place(
        &mut e,
        &format!(
            r#"[{{"symbol":"SOL_USDC_PERP","type":"limit","side":"buy","amount":1,"price":140,"clientOrderId":"{ENTRY}"}}]"#
        ),
    );
    let out = actions(&mut e);
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(out.iter().any(|a| matches!(
        a,
        Action::Notice(Notice::CommandFailed { error, .. }) if error.message.contains("reserved")
    )));
}

#[test]
fn cancelling_an_unfilled_entry_cancels_both_legs_in_the_same_command() {
    let mut e = bracket("0");
    cancel(&mut e, &["100"]);
    through_legs(&mut e);
    assert_eq!(finished(&idle(&mut e)).unwrap(), "[]");
}

#[test]
fn a_fill_in_the_store_keeps_the_legs_and_reads_nothing() {
    let mut e = bracket("0.4");
    cancel(&mut e, &["100"]);
    let r = next(&mut e);
    assert!(is_cancel(&r, "100"));
    reply(
        &mut e,
        &r,
        200,
        &cancel_reply("100", ENTRY, "Cancelled", "0.4"),
    );
    assert!(finished(&idle(&mut e)).is_ok());
}

#[test]
fn a_fill_seen_only_in_the_cancel_reply_keeps_the_legs() {
    let mut e = bracket("0");
    cancel(&mut e, &["100"]);
    let r = next(&mut e);
    reply(
        &mut e,
        &r,
        200,
        &cancel_reply("100", ENTRY, "Cancelled", "0.2"),
    );
    assert!(finished(&idle(&mut e)).is_ok());
}

#[test]
fn a_reply_without_proof_is_read_back_from_order_history() {
    for (status, filled, legs) in [("Cancelled", "0", true), ("Cancelled", "0.3", false)] {
        let mut e = bracket("0");
        cancel(&mut e, &["100"]);
        let r = next(&mut e);
        reply(&mut e, &r, 200, "{}");
        let r = next(&mut e);
        assert_eq!(r.method, Method::Get);
        assert!(
            r.url.contains("/wapi/v1/history/orders?") && r.url.contains("orderId=100"),
            "{}",
            r.url
        );
        reply(
            &mut e,
            &r,
            200,
            &format!("[{}]", cancel_reply("100", ENTRY, status, filled)),
        );
        if legs {
            let r = next(&mut e);
            assert!(is_leg_read(&r, STOP));
            reply(
                &mut e,
                &r,
                200,
                &leg_row("101", STOP, "130", "TriggerPending"),
            );
            let r = next(&mut e);
            reply(&mut e, &r, 200, &leg_row("101", STOP, "130", "Cancelled"));
            let r = next(&mut e);
            assert!(is_leg_read(&r, TAKE));
            reply(
                &mut e,
                &r,
                200,
                &leg_row("102", TAKE, "150", "TriggerPending"),
            );
            let r = next(&mut e);
            reply(&mut e, &r, 200, &leg_row("102", TAKE, "150", "Cancelled"));
        }
        assert!(finished(&idle(&mut e)).is_ok());
    }
}

#[test]
fn a_named_leg_backpack_has_no_record_of_is_named_as_possibly_open() {
    let mut e = bracket("0");
    cancel(&mut e, &["100"]);
    let r = next(&mut e);
    reply(
        &mut e,
        &r,
        200,
        &cancel_reply("100", ENTRY, "Cancelled", "0"),
    );
    let r = next(&mut e);
    assert!(is_leg_read(&r, STOP));
    reply(
        &mut e,
        &r,
        404,
        r#"{"code":"RESOURCE_NOT_FOUND","message":"Not found"}"#,
    );
    let r = next(&mut e);
    assert!(is_leg_read(&r, TAKE));
    reply(
        &mut e,
        &r,
        200,
        &leg_row("102", TAKE, "150", "TriggerPending"),
    );
    let r = next(&mut e);
    assert!(is_cancel(&r, "102"));
    reply(&mut e, &r, 200, &leg_row("102", TAKE, "150", "Cancelled"));
    let error = finished(&idle(&mut e)).unwrap_err();
    assert!(
        error
            .message
            .contains("stop-loss of cancelled entry 100 may still be open"),
        "{}",
        error.message
    );
    assert!(
        !error.message.contains("take-profit of"),
        "{}",
        error.message
    );
}

#[test]
fn a_leg_row_that_isnt_the_entrys_protection_is_never_cancelled() {
    let same_side = leg_row("101", STOP, "130", "TriggerPending").replace("Ask", "Bid");
    let not_reducing = leg_row("101", STOP, "130", "TriggerPending")
        .replace(r#""reduceOnly":true"#, r#""reduceOnly":false"#);
    let foreign_id = leg_row("101", STOP + 8, "130", "TriggerPending");
    let other_market =
        leg_row("101", STOP, "130", "TriggerPending").replace("SOL_USDC_PERP", "BTC_USDC_PERP");
    let not_trigger = leg_row("101", STOP, "130", "New").replace(r#""triggerPrice":"130","#, "");
    for row in [
        same_side,
        not_reducing,
        foreign_id,
        other_market,
        not_trigger,
    ] {
        let mut e = bracket("0");
        cancel(&mut e, &["100"]);
        let r = next(&mut e);
        reply(
            &mut e,
            &r,
            200,
            &cancel_reply("100", ENTRY, "Cancelled", "0"),
        );
        let r = next(&mut e);
        reply(&mut e, &r, 200, &row);
        let r = next(&mut e);
        assert!(
            is_leg_read(&r, TAKE),
            "the stop-loss row is never cancelled"
        );
        reply(
            &mut e,
            &r,
            200,
            &leg_row("102", TAKE, "150", "TriggerPending"),
        );
        let r = next(&mut e);
        assert!(is_cancel(&r, "102"));
        reply(&mut e, &r, 200, &leg_row("102", TAKE, "150", "Cancelled"));
        let error = finished(&idle(&mut e)).unwrap_err();
        assert!(
            error
                .message
                .contains("stop-loss of cancelled entry 100 may still be open"),
            "{}",
            error.message
        );
    }
}

#[test]
fn a_lost_leg_cancel_stays_unknown_and_names_that_leg_and_the_unchecked_one() {
    let mut e = bracket("0");
    cancel(&mut e, &["100"]);
    let r = next(&mut e);
    reply(
        &mut e,
        &r,
        200,
        &cancel_reply("100", ENTRY, "Cancelled", "0"),
    );
    let r = next(&mut e);
    reply(
        &mut e,
        &r,
        200,
        &leg_row("101", STOP, "130", "TriggerPending"),
    );
    let r = next(&mut e);
    assert!(is_cancel(&r, "101"));
    e.handle(
        2000.0,
        Event::HttpFailed {
            request: r.id,
            error: "connection reset",
        },
    );
    let pending = next(&mut e);
    assert!(is_leg_read(&pending, TAKE));
    e.prepare_dispatch(122_001.);
    let error = finished(&idle(&mut e)).unwrap_err();
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert!(
        error
            .message
            .contains("stop-loss 101 of cancelled entry 100"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("take-profit of cancelled entry 100"),
        "{}",
        error.message
    );
}

#[test]
fn an_unconfirmed_entry_cancel_names_its_legs() {
    let mut e = bracket("0");
    cancel(&mut e, &["100"]);
    let r = next(&mut e);
    reply(&mut e, &r, 200, "{}");
    let r = next(&mut e);
    reply(&mut e, &r, 500, "oops");
    let error = finished(&idle(&mut e)).unwrap_err();
    assert!(
        error.message.contains("entry 100") && error.message.contains("may still be open"),
        "{}",
        error.message
    );
}

/// Leg 101 is in the user's own list: the cascade leaves its cancel to that
/// step, whose reply must still prove it cancelled. Order: the entry goes first.
fn mixed_cancel(user_reply: &str) -> Result<String, safe_cex_engine::VenueError> {
    let mut e = bracket("0");
    cancel(&mut e, &["101", "100"]);
    let r = next(&mut e);
    assert!(is_cancel(&r, "100"), "the linked entry is cancelled first");
    reply(
        &mut e,
        &r,
        200,
        &cancel_reply("100", ENTRY, "Cancelled", "0"),
    );
    let r = next(&mut e);
    assert!(is_leg_read(&r, STOP));
    reply(
        &mut e,
        &r,
        200,
        &leg_row("101", STOP, "130", "TriggerPending"),
    );
    let r = next(&mut e);
    assert!(
        is_leg_read(&r, TAKE),
        "101 is cancelled by the user's own step"
    );
    reply(
        &mut e,
        &r,
        200,
        &leg_row("102", TAKE, "150", "TriggerPending"),
    );
    let r = next(&mut e);
    assert!(is_cancel(&r, "102"));
    reply(&mut e, &r, 200, &leg_row("102", TAKE, "150", "Cancelled"));
    let r = next(&mut e);
    assert!(is_cancel(&r, "101"));
    reply(&mut e, &r, 200, user_reply);
    finished(&idle(&mut e))
}

#[test]
fn a_leg_this_command_already_cancels_is_not_cancelled_twice() {
    assert!(mixed_cancel(&leg_row("101", STOP, "130", "Cancelled")).is_ok());
}

#[test]
fn the_users_own_cancel_of_a_live_leg_must_prove_it_cancelled() {
    for body in [
        leg_row("101", STOP, "130", "TriggerPending"),
        "{}".to_owned(),
    ] {
        let error = mixed_cancel(&body).unwrap_err();
        assert!(
            error
                .message
                .contains("stop-loss 101 of cancelled entry 100 may still be open"),
            "{}",
            error.message
        );
    }
}

#[test]
fn an_unknown_entry_cancel_reports_every_cancel_it_never_attempted() {
    let (mut e, _) = ready_orders(&format!(
        "[{},{}]",
        entry_row(Some(ENTRY), "0"),
        entry_row(None, "0").replace(r#""id":"100""#, r#""id":"300""#),
    ));
    cancel(&mut e, &["100", "300"]);
    let r = next(&mut e);
    assert!(is_cancel(&r, "100"));
    reply(
        &mut e,
        &r,
        400,
        r#"{"code":"INVALID_ORDER","message":"nope"}"#,
    );
    let error = finished(&idle(&mut e)).unwrap_err();
    assert!(error.message.contains("300"), "{}", error.message);
    assert!(error.message.contains("entry 100"), "{}", error.message);
}

#[test]
fn an_unlinked_entry_cancels_as_before_with_no_reads() {
    let (mut e, _) = ready_orders(&format!("[{}]", entry_row(None, "0")));
    cancel(&mut e, &["100"]);
    let r = next(&mut e);
    assert!(is_cancel(&r, "100"));
    reply(
        &mut e,
        &r,
        200,
        &cancel_reply("100", 0, "Cancelled", "0").replace(r#""clientId":0"#, r#""clientId":null"#),
    );
    assert!(finished(&idle(&mut e)).is_ok());
}

#[test]
fn a_reply_that_never_reports_a_client_id_fails_closed_for_an_unidentified_entry() {
    for body in [
        cancel_reply("100", 0, "Cancelled", "0").replace(r#""clientId":0,"#, ""),
        "{}".to_owned(),
    ] {
        let (mut e, _) = ready_orders(&format!("[{}]", entry_row(None, "0")));
        cancel(&mut e, &["100"]);
        let r = next(&mut e);
        reply(&mut e, &r, 200, &body);
        let error = finished(&idle(&mut e)).unwrap_err();
        assert!(
            error.message.contains("Entry 100 was cancelled")
                && error.message.contains("didn’t report its client ID"),
            "{}",
            error.message
        );
        assert_eq!(
            safe_cex_engine::test_support::cancelled_ids(&error),
            ["100"]
        );
    }
    // A plain client ID the store knows rules a link out with no reply evidence.
    let (mut e, _) = ready_orders(&format!("[{}]", entry_row(Some(42), "0")));
    cancel(&mut e, &["100"]);
    let r = next(&mut e);
    reply(&mut e, &r, 200, "{}");
    assert!(finished(&idle(&mut e)).is_ok());
}

#[test]
fn a_leg_cancel_reply_that_doesnt_prove_the_leg_cancelled_names_it() {
    for body in [
        leg_row("101", STOP, "130", "TriggerPending"),
        leg_row("999", STOP, "130", "Cancelled"),
        "{}".to_owned(),
    ] {
        let mut e = bracket("0");
        cancel(&mut e, &["100"]);
        let r = next(&mut e);
        reply(
            &mut e,
            &r,
            200,
            &cancel_reply("100", ENTRY, "Cancelled", "0"),
        );
        let r = next(&mut e);
        reply(
            &mut e,
            &r,
            200,
            &leg_row("101", STOP, "130", "TriggerPending"),
        );
        let r = next(&mut e);
        assert!(is_cancel(&r, "101"));
        reply(&mut e, &r, 200, &body);
        let r = next(&mut e);
        reply(
            &mut e,
            &r,
            200,
            &leg_row("102", TAKE, "150", "TriggerPending"),
        );
        let r = next(&mut e);
        reply(&mut e, &r, 200, &leg_row("102", TAKE, "150", "Cancelled"));
        let error = finished(&idle(&mut e)).unwrap_err();
        assert!(
            error
                .message
                .contains("stop-loss 101 of cancelled entry 100 may still be open"),
            "{}",
            error.message
        );
    }
}

#[test]
fn brackets_in_one_command_never_share_a_stem() {
    let (mut e, _) = ready();
    let bracket = r#"{"symbol":"SOL_USDC_PERP","type":"limit","side":"buy","amount":1,"price":140,"stopLoss":130}"#;
    place(&mut e, &format!("[{}]", vec![bracket; 40].join(",")));
    let mut stems = std::collections::HashSet::new();
    for _ in 0..80 {
        let Some(r) = requests(&mut e).pop() else {
            break;
        };
        let body: serde_json::Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
        let client = body["clientId"].as_u64().unwrap() as u32;
        if client & 7 == 2 {
            assert!(stems.insert(client >> 3), "a stem was reused");
        }
        reply(&mut e, &r, 200, r#"{"id":"1"}"#);
    }
    assert_eq!(stems.len(), 40);
}

#[test]
fn a_reply_revealing_a_link_the_store_never_knew_fails_naming_the_entry() {
    let (mut e, _) = ready_orders(&format!("[{}]", entry_row(None, "0")));
    cancel(&mut e, &["100"]);
    let r = next(&mut e);
    reply(
        &mut e,
        &r,
        200,
        &cancel_reply("100", ENTRY, "Cancelled", "0"),
    );
    let error = finished(&idle(&mut e)).unwrap_err();
    assert!(
        error.message.contains("Entry 100 was cancelled")
            && error.message.contains("may still be open"),
        "{}",
        error.message
    );
}

#[test]
fn an_engine_sealed_leg_cancel_names_the_legs_and_the_unattempted_cancels_once() {
    let (mut e, _) = ready_orders(&format!(
        "[{},{},{},{}]",
        entry_row(Some(ENTRY), "0"),
        leg_row("101", STOP, "130", "TriggerPending"),
        leg_row("102", TAKE, "150", "TriggerPending"),
        entry_row(None, "0").replace(r#""id":"100""#, r#""id":"300""#),
    ));
    cancel(&mut e, &["100", "300"]);
    let r = next(&mut e);
    reply(
        &mut e,
        &r,
        200,
        &cancel_reply("100", ENTRY, "Cancelled", "0"),
    );
    let r = next(&mut e);
    reply(
        &mut e,
        &r,
        200,
        &leg_row("101", STOP, "130", "TriggerPending"),
    );
    let r = next(&mut e);
    assert!(is_cancel(&r, "101"));
    reply(&mut e, &r, 503, "unavailable");
    let pending = next(&mut e);
    assert!(is_leg_read(&pending, TAKE));
    e.prepare_dispatch(122_001.);
    let error = finished(&idle(&mut e)).unwrap_err();
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    for name in [
        "stop-loss 101 of cancelled entry 100",
        "take-profit of cancelled entry 100",
        "Not cancelled, because Backpack didn’t confirm an earlier call",
    ] {
        assert_eq!(error.message.matches(name).count(), 1, "{}", error.message);
    }
    assert!(error.message.contains(": 300"), "{}", error.message);
    let rows = error.elements.as_ref().expect("journaled rows");
    assert!(
        rows.iter().any(|row| matches!(
            &row.result,
            safe_cex_engine::write_plan::ElementResult::NotSent { error: Some(cause) }
                if cause.message.contains("Not attempted")
        )),
        "{rows:?}"
    );
}

#[test]
fn a_malformed_client_id_in_the_reply_does_not_rule_a_link_out() {
    for client in [r#""not-a-number""#, "4294967296"] {
        let (mut e, _) = ready_orders(&format!("[{}]", entry_row(None, "0")));
        cancel(&mut e, &["100"]);
        let r = next(&mut e);
        let body = cancel_reply("100", 0, "Cancelled", "0")
            .replace(r#""clientId":0"#, &format!(r#""clientId":{client}"#));
        reply(&mut e, &r, 200, &body);
        let error = finished(&idle(&mut e)).unwrap_err();
        assert!(
            error.message.contains("didn’t report its client ID"),
            "{}",
            error.message
        );
    }
}

#[test]
fn a_revealed_link_survives_a_later_unknown_cancel_in_a_plain_command() {
    let (mut e, _) = ready_orders(&format!(
        "[{},{}]",
        entry_row(None, "0"),
        entry_row(Some(42), "0").replace(r#""id":"100""#, r#""id":"300""#),
    ));
    cancel(&mut e, &["100", "300"]);
    let first = next(&mut e);
    assert!(is_cancel(&first, "100"));
    reply(
        &mut e,
        &first,
        200,
        &cancel_reply("100", ENTRY, "Cancelled", "0"),
    );
    let second = next(&mut e);
    assert!(is_cancel(&second, "300"));
    reply(
        &mut e,
        &second,
        400,
        r#"{"code":"INVALID_ORDER","message":"nope"}"#,
    );
    let error = finished(&actions(&mut e)).unwrap_err();
    assert!(
        error.message.contains("Entry 100 was cancelled"),
        "{}",
        error.message
    );
}

#[test]
fn independent_cleanup_survives_a_503_leg_cancel() {
    let (mut e, _) = ready_orders(&format!(
        "[{},{},{}]",
        entry_row(Some(ENTRY), "0"),
        leg_row("101", STOP, "130", "TriggerPending"),
        leg_row("102", TAKE, "150", "TriggerPending")
    ));
    cancel(&mut e, &["100"]);
    let r = next(&mut e);
    reply(
        &mut e,
        &r,
        200,
        &cancel_reply("100", ENTRY, "Cancelled", "0"),
    );
    let r = next(&mut e);
    reply(
        &mut e,
        &r,
        200,
        &leg_row("101", STOP, "130", "TriggerPending"),
    );
    let r = next(&mut e);
    assert!(is_cancel(&r, "101"));
    reply(&mut e, &r, 503, "unavailable");
    let r = next(&mut e);
    assert!(is_leg_read(&r, TAKE));
    reply(
        &mut e,
        &r,
        200,
        &leg_row("102", TAKE, "150", "TriggerPending"),
    );
    let r = next(&mut e);
    assert!(is_cancel(&r, "102"));
    reply(&mut e, &r, 200, &leg_row("102", TAKE, "150", "Cancelled"));
    let error = finished(&idle(&mut e)).unwrap_err();
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert!(error.message.contains("stop-loss"), "{}", error.message);
    assert!(!error.message.contains("take-profit"), "{}", error.message);
}
