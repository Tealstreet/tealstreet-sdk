//! Our own stops that became larger than their position (TEAL-1543).
use super::*;
use safe_cex_engine::{Notice, VenueAction};

const DUE: u32 = 900;
/// The read of a coin's stops right before a smaller one goes out.
const FRESH: &str = "/stopOrders?status=active&symbol=XBTUSDTM";
const LIMIT: &str = r#"{"symbol":"BTCUSDT","type":"limit","price":99,"side":"buy","amount":20,"stopLoss":80,"takeProfit":120}"#;

/// A resting stop for a size, as KuCoin lists it.
fn sized(id: &str, client: &str, lots: u32) -> String {
    leg_row(id, "down", "80")
        .replace(&format!("{id}-client"), client)
        .replace(r#""closeOrder":true"#, r#""closeOrder":false"#)
        .replace(r#""size":0"#, &format!(r#""size":{lots}"#))
        .replace(r#""status":"done""#, r#""status":"open""#)
}
fn ours(lots: u32) -> String {
    sized("old", "ts-sent", lots)
}
fn stops(rows: &[String]) -> String {
    let count = format!(r#""totalNum":{}"#, rows.len());
    Harness::page(&rows.join(","), 1).replace(r#""totalNum":1"#, &count)
}
fn long(lots: u32) -> String {
    long_position().replace(r#""currentQty":10"#, &format!(r#""currentQty":{lots}"#))
}

/// The stops to make smaller now, and when to ask again.
fn due(h: &mut Harness) -> serde_json::Value {
    h.event(Event::Command(Command::Venue {
        command: DUE,
        action: VenueAction::FilledPartsDue,
    }));
    let done = |action: &Action| matches!(action, Action::Notice(Notice::CommandDone { command, .. }) if *command == DUE);
    let index = h.actions.iter().position(done).expect("answered at once");
    let Action::Notice(Notice::CommandDone { result, .. }) = h.actions.remove(index) else {
        unreachable!()
    };
    serde_json::from_str(&result).unwrap()
}
fn nothing(h: &mut Harness) -> bool {
    due(h)["due"] == serde_json::json!([])
}
fn one(id: &str, again: bool) -> serde_json::Value {
    serde_json::json!([{ "id": id, "again": again }])
}

/// Without an answer to its pings the account's stream would be closed after 10 s.
fn pong(h: &mut Harness) {
    let socket = h.socket;
    let text = r#"{"type":"pong"}"#;
    h.event(Event::WsMessage { socket, text });
}

/// Reads the account for this long, and asks after each read, as the owner of the stops does.
fn watch(h: &mut Harness, stops: &str, positions: &str, ms: f64) {
    let end = h.now + ms;
    while h.now < end {
        due(h);
        pong(h);
        read_account(h, stops, positions);
    }
}

/// An account whose stop has been larger than its position for long enough.
fn oversized(stops: &str, positions: &str) -> Harness {
    let mut h = listed(positions);
    pong(&mut h);
    read_account(&mut h, stops, positions);
    watch(&mut h, stops, positions, 10_000.0);
    h
}

fn fit(h: &mut Harness, id: &str) {
    h.engine
        .store_mut()
        .observe_ticker_fields("BTCUSDT", 1 << 2 | 1 << 3 | 1 << 4);
    h.event(Event::Command(Command::CoverFilledPart {
        command: 7,
        id: id.into(),
    }));
}

fn new_stop(h: &mut Harness, hedged: bool) -> (HttpRequest, serde_json::Value) {
    sent(h, hedged).unwrap_or_else(|| panic!("no new stop was sent: {:?}", h.failures))
}

fn sent(h: &mut Harness, hedged: bool) -> Option<(HttpRequest, serde_json::Value)> {
    sent_beside(h, hedged, &stops(&[ours(20)]))
}
/// Answers the reads before a write until the new stop goes out. `fresh` are KuCoin's stops then;
/// empty, the connection fails instead.
fn sent_beside(
    h: &mut Harness,
    hedged: bool,
    fresh: &str,
) -> Option<(HttpRequest, serde_json::Value)> {
    let mode = format!(
        r#"{{"code":"200000","data":{{"positionMode":{}}}}}"#,
        u32::from(hedged)
    );
    for _ in 0..20 {
        for (path, body) in [
            (
                "getMarginMode",
                r#"{"code":"200000","data":{"marginMode":"CROSS"}}"#,
            ),
            ("getPositionMode", mode.as_str()),
            (
                "getCrossUserLeverage",
                r#"{"code":"200000","data":{"leverage":5}}"#,
            ),
            (FRESH, fresh),
        ] {
            if requested(h, path) == 0 {
                continue;
            }
            if body.is_empty() {
                let request = h.http(path);
                unanswered(h, &request);
            } else {
                h.reply(path, body);
            }
        }
        if placements(h) > 0 {
            return Some(placement(h));
        }
        settle(h, 20.0);
    }
    None
}

#[test]
fn a_stop_larger_than_its_position_is_due_once_things_are_quiet() {
    let listed_stops = stops(&[ours(20)]);
    let mut h = listed(&long(20));
    read_account(&mut h, &listed_stops, &long(20));
    let seen = h.now;
    assert!(nothing(&mut h), "it has the size of the position");

    // A stop just placed or edited is left alone first.
    read_account(&mut h, &listed_stops, &long(10));
    let answer = due(&mut h);
    assert_eq!(answer["due"], serde_json::json!([]), "{answer}");
    assert_eq!(answer["next"], seen + 10_000.0, "{answer}");
    watch(&mut h, &listed_stops, &long(10), 10_000.0);
    assert_eq!(due(&mut h)["due"], one("old", false));

    // Each further change starts the short wait again.
    read_account(&mut h, &listed_stops, &long(9));
    let changed = h.now;
    assert_eq!(due(&mut h)["next"], changed + 3_000.0);
    watch(&mut h, &listed_stops, &long(9), 3_000.0);
    assert_eq!(due(&mut h)["due"], one("old", false));

    // A position that grew back needs nothing.
    read_account(&mut h, &listed_stops, &long(20));
    assert!(nothing(&mut h));
}

#[test]
fn a_position_that_keeps_changing_puts_it_off_for_half_a_minute_at_most() {
    let listed_stops = stops(&[ours(20)]);
    let mut h = listed(&long(10));
    read_account(&mut h, &listed_stops, &long(10));
    let since = h.now;
    let mut lots = 10;
    while nothing(&mut h) {
        assert!(h.now - since < 35_000.0, "never due");
        lots = 19 - lots;
        read_account(&mut h, &listed_stops, &long(lots));
    }
    assert!(h.now - since >= 30_000.0, "after {} ms", h.now - since);
}

#[test]
fn only_a_current_list_of_positions_makes_a_stop_due() {
    let listed_stops = stops(&[ours(20)]);
    let mut h = oversized(&listed_stops, &long(10));
    assert_eq!(due(&mut h)["due"], one("old", false));
    h.now += 16_000.0;
    assert!(nothing(&mut h), "the list is old");
    fit(&mut h, "old");
    assert_eq!(failed(&h).outcome, Some(Outcome::NotSent));
    assert_eq!(placements(&h), 0);

    let mut h = oversized(&listed_stops, &long(10));
    let socket = h.socket;
    h.event(Event::WsClosed { socket, code: 1006 });
    assert!(nothing(&mut h), "the account's stream is down");
}

#[test]
fn the_smaller_stop_rests_before_the_old_one_is_cancelled() {
    for hedged in [false, true] {
        let (held, row) = if hedged {
            let row = ours(20).replace(r#""positionSide":"BOTH""#, r#""positionSide":"LONG""#);
            (hedged_long(), row)
        } else {
            (long(10), ours(20))
        };
        let mut h = oversized(&stops(&[row]), &held);
        assert_eq!(due(&mut h)["due"], one("old", false));
        fit(&mut h, "old");
        let (request, body) = new_stop(&mut h, hedged);
        assert!(request.url.ends_with("/api/v1/orders"), "{}", request.url);
        assert_eq!(body["size"], "10", "{body}");
        assert_eq!(body["side"], "sell", "{body}");
        assert_eq!(body["stop"], "down", "{body}");
        assert_eq!(body["stopPrice"], "80", "{body}");
        assert_eq!(body["reduceOnly"], true, "{body}");
        assert_ne!(body["closeOrder"], true, "{body}");
        let client = body["clientOid"].as_str().unwrap();
        assert!(
            client.starts_with("ts-fit-") && client.len() <= 40,
            "{client}"
        );
        assert_eq!(requested(&h, "/orders/old"), 0, "the old one still rests");
        assert!(nothing(&mut h), "one at a time");

        accept(&mut h, &request, "new");
        let cancel = h.http("/api/v1/orders/old");
        assert_eq!(cancel.method, Method::Delete);
        assert!(notices(&h).is_empty(), "{:?}", notices(&h));
        h.respond(&cancel, 200, CANCELLED);
        settle(&mut h, 30.0);
        let proof = h.http("/api/v1/orders/old");
        assert_eq!(proof.method, Method::Get);
        h.respond(&proof, 200, r#"{"code":"200000","data":{"id":"old","isActive":false,"cancelExist":true,"size":20,"filledSize":0}}"#);
        assert_eq!(done(&h), Some(r#"["new"]"#), "{:?}", h.failures);
        assert_eq!(
            notices(&h),
            [
                "Your BTCUSDT stop was larger than your position, and KuCoin would have cancelled it \
                 without closing anything. It is now 0.01 BTC instead of 0.02 BTC."
            ]
        );
    }
}

/// KuCoin's own word on a cancelled stop of `size` lots.
fn settled(id: &str, size: u32, filled: u32) -> String {
    format!(
        r#"{{"code":"200000","data":{{"id":"{id}","isActive":false,"cancelExist":{},"size":{size},"filledSize":{filled}}}}}"#,
        filled == 0
    )
}

#[test]
fn a_position_that_changed_meanwhile_keeps_its_old_stop() {
    for (name, since, held, filled, fired) in [
        ("it grew, but less than the old stop", 0, 15, false, false),
        ("it grew past the old stop", 0, 30, false, false),
        ("an order was just filled", 0, 10, true, false),
        ("filled after a long time too large", 31, 10, true, false),
        ("the smaller one fired first", 0, 15, false, true),
    ] {
        let listed_stops = stops(&[ours(20)]);
        let mut h = oversized(&listed_stops, &long(10));
        watch(&mut h, &listed_stops, &long(10), f64::from(since) * 1_000.0);
        fit(&mut h, "old");
        let (request, _) = new_stop(&mut h, false);
        read_account(&mut h, &listed_stops, &long(held));
        if filled {
            h.ws(
                "/contractMarket/tradeOrders",
                &entry_event("other", "filled", 10),
            );
        }
        accept(&mut h, &request, "new");
        assert_eq!(requested(&h, "/orders/old"), 0, "{name}");
        let cancel = h.http("/api/v1/orders/new");
        assert_eq!(cancel.method, Method::Delete, "{name}");
        h.respond(&cancel, 200, CANCELLED);
        settle(&mut h, 30.0);
        let proof = h.http("/api/v1/orders/new");
        assert_eq!(proof.method, Method::Get, "{name}");
        h.respond(&proof, 200, &settled("new", 10, if fired { 10 } else { 0 }));
        settle(&mut h, 30.0);
        assert_eq!(requested(&h, "/orders/old"), 0, "{name}");
        assert!(notices(&h).is_empty(), "{name}: {:?}", notices(&h));
        if fired {
            let error = failed(&h);
            assert_eq!(
                error.message,
                "The smaller stop for your BTCUSDT long position fired before it could be \
                 cancelled. The old, larger one may still be open. Check your position and open \
                 orders."
            );
            continue;
        }
        assert_eq!(done(&h), Some(r#"["old"]"#), "{name}: {:?}", h.failures);
        // once things are quiet, the old one is judged by the new size
        watch(&mut h, &listed_stops, &long(held), 11_000.0);
        let due = due(&mut h)["due"].clone();
        match held < 20 {
            true => assert_eq!(due[0]["id"], "old", "{name}"),
            false => assert_eq!(due, serde_json::json!([]), "{name}"),
        }
    }
}

#[test]
fn a_cancel_without_an_answer_names_both_stops() {
    // (lots open, the stop that is cancelled, what the trader is told, what is due once both are listed)
    for (held, id, words, later) in [
        (
            10,
            "old",
            "A smaller stop for your BTCUSDT long position is in place, but cancelling the old, \
             larger one wasn’t confirmed, so it may still be open. If both fire, they can close up \
             to the sum of their sizes. Check your open orders.",
            serde_json::json!([]),
        ),
        (
            15,
            "new",
            "Your BTCUSDT long position changed while its stop was being made smaller, so the old \
             stop stays. Cancelling the smaller one wasn’t confirmed, so both may still be open. \
             If both fire, they can close up to the sum of their sizes. Check your open orders.",
            one("old", false),
        ),
    ] {
        let listed_stops = stops(&[ours(20)]);
        let mut h = oversized(&listed_stops, &long(10));
        fit(&mut h, "old");
        let (request, body) = new_stop(&mut h, false);
        read_account(&mut h, &listed_stops, &long(held));
        accept(&mut h, &request, "new");
        let cancel = h.http(&format!("/api/v1/orders/{id}"));
        unanswered(&mut h, &cancel);
        settle(&mut h, 30.0);
        let error = failed(&h);
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        assert_eq!(error.message, words);
        let client = body["clientOid"].as_str().unwrap();
        let both = stops(&[ours(20), sized("new", client, 10)]);
        watch(&mut h, &both, &long(held), 9_000.0);
        assert!(nothing(&mut h), "no second one beside two that may rest");
        watch(&mut h, &both, &long(held), 8_000.0);
        assert_eq!(due(&mut h)["due"], later, "{held}");
    }
}

/// Two devices made one stop smaller at the same moment: the one that came second takes its own back.
#[test]
fn of_two_smaller_stops_for_the_same_one_the_second_is_taken_back() {
    let listed_stops = stops(&[ours(20)]);
    let mut h = oversized(&listed_stops, &long(10));
    fit(&mut h, "old");
    let (request, body) = new_stop(&mut h, false);
    accept(&mut h, &request, "new");
    let cancel = h.http("/api/v1/orders/old");
    h.respond(
        &cancel,
        200,
        r#"{"code":"100004","msg":"The order cannot be canceled."}"#,
    );
    settle(&mut h, 30.0);
    let proof = h.http("/api/v1/orders/old");
    h.respond(&proof, 200, &settled("old", 20, 0));
    settle(&mut h, 30.0);
    // both were placed in the same millisecond, so the ID decides
    let client = body["clientOid"].as_str().unwrap();
    let rows = [
        sized("another", "ts-fit-another", 10),
        sized("new", client, 10),
    ];
    h.reply(FRESH, &stops(&rows));
    settle(&mut h, 30.0);
    let withdraw = h.http("/api/v1/orders/new");
    assert_eq!(withdraw.method, Method::Delete);
    assert_eq!(requested(&h, "/api/v1/orders/another"), 0);
    h.respond(
        &withdraw,
        200,
        r#"{"code":"200000","data":{"cancelledOrderIds":["new"]}}"#,
    );
    let error = failed(&h);
    assert_ne!(error.outcome, Some(Outcome::Unknown));
    assert!(error.message.contains("taken back"), "{}", error.message);
    assert!(notices(&h).is_empty(), "{:?}", notices(&h));
}

#[test]
fn a_caller_cannot_use_the_mark_of_our_own_stops() {
    for id in ["ts-", "ts-mine", "ts-fit-mine", "tsmine"] {
        let order = format!(
            r#"{{"symbol":"BTCUSDT","type":"limit","price":99,"side":"buy","amount":4,"clientOrderId":"{id}"}}"#
        );
        let mut h = listed(&long(10));
        place(&mut h, &[&order]);
        assert_eq!(placements(&h) == 1, id == "tsmine", "{id}");
        if id != "tsmine" {
            let error = failed(&h);
            assert_eq!(error.outcome, Some(Outcome::NotSent), "{id}");
            assert!(error.message.contains("can’t start with ts-"), "{id}");
        }
    }
}

/// KuCoin may send no price of a quiet coin for longer than an edit accepts.
#[test]
fn only_a_current_price_past_the_trigger_holds_the_smaller_stop_back() {
    let mut h = oversized(&stops(&[ours(20)]), &long(10));
    h.event(Event::Command(Command::CoverFilledPart {
        command: 7,
        id: "old".into(),
    }));
    let (request, body) = new_stop(&mut h, false);
    assert_eq!(body["size"], "10", "{body}");
    accept(&mut h, &request, "new");
    assert_eq!(h.http("/api/v1/orders/old").method, Method::Delete);

    let mut h = oversized(&stops(&[ours(20)]), &long(10));
    h.engine
        .store_mut()
        .update_ticker("BTCUSDT", |ticker| ticker.last = 79.0);
    fit(&mut h, "old");
    assert!(sent(&mut h, false).is_none());
    let error = failed(&h);
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(
        error.message.contains("already crossed the last price"),
        "{}",
        error.message
    );
}

#[test]
fn a_refused_smaller_stop_keeps_the_old_one_and_is_tried_again_later() {
    let listed_stops = stops(&[ours(20)]);
    let mut h = oversized(&listed_stops, &long(10));
    fit(&mut h, "old");
    let (request, _) = new_stop(&mut h, false);
    h.respond(&request, 200, REFUSED);
    settle(&mut h, 30.0);
    let error = failed(&h);
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert!(
        error
            .message
            .starts_with("Your BTCUSDT stop is larger than your position")
            && error.message.contains("Balance insufficient")
            && error.message.ends_with("Check your position and its stop."),
        "{}",
        error.message
    );
    assert_eq!(requested(&h, "/orders/old"), 0);
    assert!(notices(&h).is_empty(), "{:?}", notices(&h));
    assert!(nothing(&mut h), "not at once");
    watch(&mut h, &listed_stops, &long(10), 6_000.0);
    assert_eq!(due(&mut h)["due"], one("old", true));
}

#[test]
fn a_later_list_of_stops_settles_a_smaller_stop_without_an_answer() {
    for arrived in [true, false] {
        let listed_stops = stops(&[ours(20)]);
        let mut h = oversized(&listed_stops, &long(10));
        fit(&mut h, "old");
        let (request, body) = new_stop(&mut h, false);
        unanswered(&mut h, &request);
        settle(&mut h, 30.0);
        assert_eq!(failed(&h).outcome, Some(Outcome::Unknown));
        let end = h.now + 9_000.0;
        while h.now < end {
            pong(&mut h);
            read_account(&mut h, &listed_stops, &long(10));
            assert!(nothing(&mut h));
        }
        fit(&mut h, "old");
        assert_eq!(failed(&h).outcome, Some(Outcome::NotSent));
        let later = match arrived {
            true => stops(&[
                ours(20),
                sized("new", body["clientOid"].as_str().unwrap(), 10),
            ]),
            false => listed_stops,
        };
        watch(&mut h, &later, &long(10), 5_000.0);
        match arrived {
            true => assert!(nothing(&mut h), "the one that rests covers the position"),
            false => assert_eq!(due(&mut h)["due"], one("old", true)),
        }
        assert_eq!(placements(&h), 0);
        assert_eq!(requested(&h, "/orders/old"), 0);
    }
}

#[test]
fn every_other_stop_is_left_alone() {
    let whole = |price| leg_row("other", "down", price);
    for (name, rows, left) in [
        ("from elsewhere", vec![sized("old", "site", 20)], true),
        ("no client ID", vec![sized("old", "", 20)], true),
        ("for the whole position", vec![whole("80")], true),
        ("no larger", vec![ours(10)], true),
        ("smaller", vec![ours(4)], true),
        (
            "a take profit",
            vec![
                ours(20)
                    .replace(r#""stop":"down""#, r#""stop":"up""#)
                    .replace(r#""stopPrice":"80""#, r#""stopPrice":"120""#),
            ],
            true,
        ),
        (
            "another closes all before it",
            vec![ours(20), whole("85")],
            true,
        ),
        (
            "another closes all after it",
            vec![ours(20), whole("75")],
            false,
        ),
    ] {
        let mut h = oversized(&stops(&rows), &long(10));
        assert_eq!(nothing(&mut h), left, "{name}");
        if left {
            fit(&mut h, "old");
            assert_eq!(failed(&h).outcome, Some(Outcome::NotSent), "{name}");
            settle(&mut h, 100.0);
            assert_eq!(placements(&h), 0, "{name}");
        }
    }
}

/// Two devices may send the same command within seconds of each other.
#[test]
fn a_stop_from_another_device_keeps_a_second_one_from_going_out() {
    let twin = || sized("other", "ts-fit-other", 10);
    let old = stops(&[ours(20)]);
    for (fresh, words, told) in [
        (stops(&[ours(20), twin()]), "was just placed", 0),
        (stops(&[twin()]), "no longer lists this stop", 0),
        (
            old.replace(r#""totalNum":1"#, r#""totalNum":101"#),
            "couldn't be read",
            1,
        ),
        (
            r#"{"code":"400100","msg":"no"}"#.to_owned(),
            "couldn't be read",
            1,
        ),
    ] {
        let mut h = oversized(&old, &long(10));
        fit(&mut h, "old");
        assert!(sent_beside(&mut h, false, &fresh).is_none(), "{words}");
        let error = failed(&h);
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{words}");
        assert!(error.message.contains(words), "{}", error.message);
        assert_eq!(requested(&h, "/orders/old"), 0, "{words}");
        assert_eq!(notices(&h).len(), told, "{:?}", notices(&h));

        // Once the other one is in our own list, nothing is due while it covers the position.
        watch(&mut h, &stops(&[ours(20), twin()]), &long(10), 6_000.0);
        assert!(nothing(&mut h), "{words}");
        watch(&mut h, &old, &long(10), 6_000.0);
        assert_eq!(due(&mut h)["due"][0]["id"], "old", "{words}");
    }
}

/// Nothing is sent on a guess, and the trader hears of it once until a list could be read again.
#[test]
fn a_list_of_stops_that_cannot_be_read_is_told_once() {
    let old = stops(&[ours(20)]);
    let refused = r#"{"code":"400100","msg":"no"}"#.to_owned();
    let another = stops(&[ours(20), sized("other", "ts-fit-other", 10)]);
    let mut h = oversized(&old, &long(10));
    for (step, (fresh, told)) in [
        (String::new(), 1),
        (refused.clone(), 1),
        (another, 1),
        (refused, 2),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(due(&mut h)["due"], one("old", step > 0), "{step}");
        fit(&mut h, "old");
        assert!(sent_beside(&mut h, false, &fresh).is_none(), "{step}");
        assert_eq!(failed(&h).outcome, Some(Outcome::NotSent), "{step}");
        assert_eq!(notices(&h).len(), told, "{step}: {:?}", notices(&h));
        watch(&mut h, &old, &long(10), 45_000.0);
    }
    assert_eq!(
        notices(&h)[0],
        "Your BTCUSDT stop is larger than your position, and KuCoin would cancel it without closing anything. KuCoin's open stops couldn't be read, so it wasn't made smaller yet. This is tried again."
    );
}

/// KuCoin makes the stop of a limit entry itself, without a client ID.
#[test]
fn the_attached_stop_of_our_own_entry_is_made_smaller_too() {
    for (filled_at, found) in [
        ("1610000020000000000", true),
        ("1610000900000000000", false),
    ] {
        let mut h = listed(NO_POSITION);
        place(&mut h, &[LIMIT]);
        let (entry, body) = placement(&mut h);
        assert!(entry.url.contains("/api/v1/st-orders"), "{}", entry.url);
        let client = body["clientOid"].as_str().unwrap().to_owned();
        assert!(client.starts_with("ts-"), "{client}");
        accept(&mut h, &entry, "entry");
        h.ws(
            "/contractMarket/tradeOrders",
            &entry_event(&client, "filled", 20)
                .replace(r#""size":10"#, r#""size":20"#)
                .replace("1610000020000000000", filled_at),
        );
        let leg = sized("old", "", 20)
            .replace(r#""clientOid":"""#, r#""clientOid":null"#)
            .replace("1610000000000", "1610000020030");
        let listed_stops = stops(&[leg]);
        watch(&mut h, &listed_stops, &long(20), 10_000.0);
        assert!(nothing(&mut h));
        watch(&mut h, &listed_stops, &long(10), 4_000.0);
        let expected = match found {
            true => one("old", false),
            false => serde_json::json!([]),
        };
        assert_eq!(due(&mut h)["due"], expected);
    }
}

/// Only orders that may need a smaller stop later carry the mark.
#[test]
fn sized_stops_and_entries_with_a_stop_are_marked() {
    let stop = |lots| WHOLE_LONG_STOP.replace(r#""amount":10"#, &format!(r#""amount":{lots}"#));
    for (order, marked) in [
        (stop(4), true),
        (stop(10), false),
        (LIMIT.to_owned(), true),
        (
            r#"{"symbol":"BTCUSDT","type":"limit","price":99,"side":"buy","amount":4}"#.to_owned(),
            false,
        ),
    ] {
        let mut h = listed(&long(10));
        place(&mut h, &[&order]);
        let (_, body) = placement(&mut h);
        let client = body["clientOid"].as_str().unwrap();
        assert_eq!(client.starts_with("ts-"), marked, "{body}");
    }
}
