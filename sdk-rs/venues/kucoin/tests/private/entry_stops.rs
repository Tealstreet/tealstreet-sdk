//! Market entries whose stop and take profit go out as orders of their own (TEAL-1543, TEAL-1560).
#[path = "fit_stops.rs"]
mod fit_stops;
use super::*;
use safe_cex_engine::Method;
use safe_cex_engine::error::Outcome;
use safe_cex_engine::log::code;

const LONG: &str = r#"{"symbol":"BTCUSDT","type":"market","side":"buy","amount":10,"stopLoss":80,"takeProfit":120}"#;
const SHORT: &str = r#"{"symbol":"BTCUSDT","type":"market","side":"sell","amount":10,"stopLoss":120,"takeProfit":80}"#;
const FLIP: &str = r#"{"symbol":"BTCUSDT","type":"market","side":"buy","amount":20,"stopLoss":80,"takeProfit":120}"#;
const REFUSED: &str = r#"{"code":"300003","msg":"Balance insufficient"}"#;
const CANCELLED: &str = r#"{"code":"200000","data":{"cancelledOrderIds":["any"]}}"#;

/// An account whose positions were just read, with a current price.
fn listed(positions: &str) -> Harness {
    let mut h = Harness::new();
    h.ready();
    read_account(&mut h, EMPTY, positions);
    h.engine
        .store_mut()
        .observe_ticker_fields("BTCUSDT", 1 << 2 | 1 << 3 | 1 << 4);
    h
}

fn place(h: &mut Harness, orders: &[&str]) {
    h.event(Event::Command(Command::PlaceOrders {
        command: 7,
        orders: orders
            .iter()
            .map(|order| serde_json::from_str(order).unwrap())
            .collect(),
    }));
}

fn is_placement(action: &Action) -> bool {
    matches!(action, Action::Http(request) if request.method == Method::Post && request.url.contains("orders"))
}

fn placements(h: &Harness) -> usize {
    h.actions.iter().filter(|a| is_placement(a)).count()
}

/// The one placement under way, and what it says.
fn placement(h: &mut Harness) -> (HttpRequest, serde_json::Value) {
    assert_eq!(placements(h), 1, "one placement at a time");
    let index = h.actions.iter().position(is_placement).unwrap();
    let Action::Http(request) = h.actions.remove(index) else {
        unreachable!()
    };
    let body = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    (request, body)
}

fn unanswered(h: &mut Harness, request: &HttpRequest) {
    h.event(Event::HttpFailed {
        request: request.id,
        error: "connection reset",
    });
}

/// Lets the next `ms` pass.
fn settle(h: &mut Harness, ms: f64) {
    let end = h.now + ms;
    while let Some(index) = h
        .actions
        .iter()
        .position(|a| matches!(a, Action::SetTimer { at_ms, .. } if *at_ms <= end))
    {
        let Action::SetTimer { timer, at_ms } = h.actions.remove(index) else {
            unreachable!()
        };
        h.now = h.now.max(at_ms);
        h.event(Event::TimerFired { timer });
    }
}

fn accept(h: &mut Harness, request: &HttpRequest, id: &str) {
    h.respond(
        request,
        200,
        &format!(r#"{{"code":"200000","data":{{"orderId":"{id}"}}}}"#),
    );
    settle(h, 30.0);
}

fn notices(h: &Harness) -> Vec<&str> {
    h.actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(safe_cex_engine::Notice::Event(event))
                if event.code == code::ENTRY_STOP =>
            {
                Some(event.message.as_str())
            }
            _ => None,
        })
        .collect()
}

fn done(h: &Harness) -> Option<&str> {
    h.actions.iter().find_map(|action| match action {
        Action::Notice(safe_cex_engine::Notice::CommandDone { command: 7, result }) => {
            Some(result.as_str())
        }
        _ => None,
    })
}

fn failed(h: &Harness) -> &safe_cex_engine::VenueError {
    h.failures.last().expect("the command failed")
}

/// Sends the long entry up to the entry itself; its stop and take profit rest.
fn legs_rest() -> (Harness, HttpRequest, String) {
    legs_rest_beside(NO_POSITION, LONG)
}

fn legs_rest_beside(held: &str, order: &str) -> (Harness, HttpRequest, String) {
    let mut h = listed(held);
    place(&mut h, &[order]);
    for id in ["leg-stop", "leg-target"] {
        let (leg, _) = placement(&mut h);
        accept(&mut h, &leg, id);
    }
    let (entry, body) = placement(&mut h);
    let client = body["clientOid"].as_str().unwrap().to_owned();
    (h, entry, client)
}

fn entry_event(client: &str, event: &str, filled: u32) -> String {
    format!(
        r#"{{"orderId":"entry","clientOid":"{client}","symbol":"XBTUSDTM","side":"buy","orderType":"market","type":"{event}","status":"done","size":10,"filledSize":{filled},"remainSize":0,"price":"0","ts":1610000020000000000}}"#
    )
}

fn long_position() -> String {
    positions(&POSITION.replace("1610000000000", "1610000100000"))
}

#[test]
fn the_stop_and_take_profit_of_a_first_entry_rest_before_it_is_sent() {
    for (held, order, side, closing, stop, target, leg_side, entry_side) in [
        (
            NO_POSITION.to_owned(),
            LONG,
            "buy",
            "sell",
            ("down", "80"),
            ("up", "120"),
            None,
            None,
        ),
        // In hedge mode a long is no reason to hold back a short's own stop.
        (
            hedged_long(),
            SHORT,
            "sell",
            "buy",
            ("up", "120"),
            ("down", "80"),
            Some("SHORT"),
            Some("SHORT"),
        ),
    ] {
        let mut h = listed(&held);
        place(&mut h, &[order]);
        for (id, (direction, price)) in [("leg-stop", stop), ("leg-target", target)] {
            let (leg, body) = placement(&mut h);
            assert!(!leg.url.contains("st-orders"), "{}", leg.url);
            assert_eq!(body["closeOrder"], true, "{body}");
            assert_eq!(body["reduceOnly"], true, "{body}");
            assert_eq!(body["side"], closing, "{body}");
            assert_eq!(body["stop"], direction, "{body}");
            assert_eq!(body["stopPrice"], price, "{body}");
            assert!(body.get("size").is_none(), "{body}");
            assert_eq!(body["positionSide"].as_str(), leg_side, "{body}");
            accept(&mut h, &leg, id);
        }
        assert!(done(&h).is_none());
        let (entry, body) = placement(&mut h);
        assert!(!entry.url.contains("st-orders"), "{}", entry.url);
        assert_eq!(body["side"], side, "{body}");
        assert_eq!(body["size"], "10", "{body}");
        assert_eq!(body["positionSide"].as_str(), entry_side, "{body}");
        for absent in ["stop", "triggerStopUpPrice", "triggerStopDownPrice"] {
            assert!(body.get(absent).is_none(), "{body}");
        }
        accept(&mut h, &entry, "entry");
        assert_eq!(done(&h), Some(r#"["entry"]"#));
        assert!(h.failures.is_empty() && notices(&h).is_empty());
        assert_eq!(placements(&h), 0);
    }
}

#[test]
fn a_refused_take_profit_keeps_the_entry_back_and_cancels_the_stop() {
    let mut h = listed(NO_POSITION);
    place(&mut h, &[LONG]);
    let (stop, _) = placement(&mut h);
    accept(&mut h, &stop, "leg-stop");
    let (target, _) = placement(&mut h);
    h.respond(&target, 200, REFUSED);
    settle(&mut h, 200.0);
    assert_eq!(placements(&h), 0, "the entry stays back");
    let error = failed(&h);
    assert!(
        error
            .message
            .starts_with("Your BTCUSDT order was not sent, because its take profit was refused: ")
            && error.message.contains("Balance insufficient"),
        "{}",
        error.message
    );
    let cancel = h.http("/orders/leg-stop");
    assert_eq!(cancel.method, Method::Delete);
    h.respond(&cancel, 200, CANCELLED);
    assert!(notices(&h).is_empty());
}

#[test]
fn an_unanswered_stop_keeps_the_entry_back() {
    let mut h = listed(NO_POSITION);
    place(&mut h, &[LONG]);
    let (stop, _) = placement(&mut h);
    unanswered(&mut h, &stop);
    settle(&mut h, 200.0);
    assert_eq!(placements(&h), 0, "nothing more is sent");
    let error = failed(&h);
    assert!(
        error.message.starts_with(
            "Your BTCUSDT order was not sent, because KuCoin didn’t confirm its stop loss. The stop \
             loss may still be open."
        ),
        "{}",
        error.message
    );
}

#[test]
fn a_refused_entry_cancels_exactly_its_own_stop_and_take_profit() {
    let (mut h, entry, _) = legs_rest();
    h.respond(&entry, 200, REFUSED);
    settle(&mut h, 200.0);
    assert!(failed(&h).message.contains("Balance insufficient"));
    assert_eq!(failed(&h).outcome, Some(Outcome::Rejected));
    let stop = h.http("/orders/leg-stop");
    let target = h.http("/orders/leg-target");
    for cancel in [&stop, &target] {
        assert_eq!(cancel.method, Method::Delete);
    }
    h.respond(&stop, 200, CANCELLED);
    assert!(notices(&h).is_empty());
    unanswered(&mut h, &target);
    assert_eq!(
        notices(&h),
        [
            "Your BTCUSDT order did not go through, but KuCoin didn’t confirm cancelling its take \
             profit. The take profit may still be open. Check your open orders."
        ]
    );
}

#[test]
fn an_unanswered_entry_keeps_its_stop_and_take_profit() {
    let (mut h, entry, _) = legs_rest();
    unanswered(&mut h, &entry);
    settle(&mut h, 200.0);
    assert_eq!(requested(&h, "leg-"), 0, "both stay");
    assert_eq!(placements(&h), 0, "never sent twice");
    let error = failed(&h);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert!(
        error.message.contains(
            "KuCoin didn’t confirm your BTCUSDT order. Its stop loss and take profit may still be open."
        ),
        "{}",
        error.message
    );
}

#[test]
fn an_entry_kucoin_cancels_takes_its_stop_along_only_when_nothing_filled() {
    for filled in [0, 4] {
        let (mut h, entry, client) = legs_rest();
        accept(&mut h, &entry, "entry");
        h.ws(
            "/contractMarket/tradeOrders",
            &entry_event(&client, "canceled", filled),
        );
        let cancelled = usize::from(filled == 0);
        for leg in ["/orders/leg-stop", "/orders/leg-target"] {
            assert_eq!(requested(&h, leg), cancelled, "{leg} after {filled} filled");
        }
        assert!(notices(&h).is_empty(), "nothing is cancelled yet");
    }
}

const BOTH_CANCELLED: &str = "Your BTCUSDT market order ended without filling, so its stop loss and take profit were cancelled.";

#[test]
fn the_trader_hears_which_legs_went_with_an_unfilled_entry() {
    for target_cancelled in [true, false] {
        let (mut h, entry, client) = legs_rest();
        accept(&mut h, &entry, "entry");
        h.ws(
            "/contractMarket/tradeOrders",
            &entry_event(&client, "canceled", 0),
        );
        let stop = h.http("/orders/leg-stop");
        let target = h.http("/orders/leg-target");
        if target_cancelled {
            h.respond(&target, 200, CANCELLED);
            assert!(notices(&h).is_empty(), "one notice for both");
            h.respond(&stop, 200, CANCELLED);
            assert_eq!(notices(&h), [BOTH_CANCELLED]);
        } else {
            unanswered(&mut h, &target);
            h.respond(&stop, 200, CANCELLED);
            assert_eq!(
                notices(&h),
                [
                    "Your BTCUSDT order did not go through, but KuCoin didn’t confirm cancelling \
                     its take profit. The take profit may still be open. Check your open orders.",
                    "Your BTCUSDT market order ended without filling, so its stop loss was cancelled."
                ]
            );
        }
    }
}

#[test]
fn an_entry_is_not_sent_once_its_stop_has_ended() {
    let mut h = listed(NO_POSITION);
    place(&mut h, &[LONG]);
    let (stop, _) = placement(&mut h);
    accept(&mut h, &stop, "leg-stop");
    let (target, _) = placement(&mut h);
    h.ws(
        "/contractMarket/advancedOrders",
        &whole_stop_event("cancel").replace("whole-stop", "leg-stop"),
    );
    accept(&mut h, &target, "leg-target");
    settle(&mut h, 200.0);
    assert_eq!(placements(&h), 0);
    assert!(
        failed(&h)
            .message
            .contains("because its stop loss is no longer open"),
        "{}",
        failed(&h).message
    );
    assert_eq!(requested(&h, "/orders/leg-target"), 1);
    assert_eq!(requested(&h, "/orders/leg-stop"), 0);
}

#[test]
fn a_stop_or_take_profit_the_price_has_passed_is_refused_before_anything_is_sent() {
    for (from, to) in [
        (r#""stopLoss":80"#, r#""stopLoss":105"#),
        (r#""takeProfit":120"#, r#""takeProfit":95"#),
    ] {
        let mut h = listed(NO_POSITION);
        place(&mut h, &[&LONG.replace(from, to)]);
        settle(&mut h, 200.0);
        assert_eq!(placements(&h), 0, "{to}");
        assert_eq!(failed(&h).outcome, Some(Outcome::NotSent), "{to}");
        assert!(
            failed(&h).message.contains("the last price 100"),
            "{}",
            failed(&h).message
        );
    }
}

/// A leg that closes everything would loosen or double what protects an open position.
#[test]
fn other_entries_keep_their_attached_stop_and_take_profit() {
    let limit = LONG.replace(r#""type":"market""#, r#""type":"limit","price":99"#);
    let own = LONG.replace(
        r#""type":"market""#,
        r#""type":"market","attachedStopScope":"order""#,
    );
    let smaller = LONG.replace(r#""amount":10"#, r#""amount":4"#);
    let cases: [(&str, String, Vec<&str>, f64); 6] = [
        ("adding", long_position(), vec![LONG], 0.0),
        ("closing a short", short_position(), vec![&smaller], 0.0),
        ("limit", NO_POSITION.into(), vec![&limit], 0.0),
        ("own size only", NO_POSITION.into(), vec![&own], 0.0),
        ("two at once", NO_POSITION.into(), vec![LONG, LONG], 0.0),
        ("old price", NO_POSITION.into(), vec![LONG], 6_000.0),
    ];
    for (name, held, orders, later) in cases {
        let mut h = listed(&held);
        h.now += later;
        place(&mut h, &orders);
        let (entry, body) = placement(&mut h);
        assert!(entry.url.contains("/api/v1/st-orders"), "{name}");
        assert_eq!(body["triggerStopDownPrice"], "80", "{name}: {body}");
        assert_eq!(body["triggerStopUpPrice"], "120", "{name}: {body}");
    }

    // The list may hide a position once the account's stream is down.
    let mut h = listed(NO_POSITION);
    let socket = h.socket;
    h.event(Event::WsClosed { socket, code: 1006 });
    place(&mut h, &[LONG]);
    assert!(placement(&mut h).0.url.contains("/api/v1/st-orders"));
}

/// A second entry right after the first could add to a position the list does not show yet.
#[test]
fn a_second_entry_right_after_the_first_keeps_its_attached_stop() {
    let (mut h, entry, _) = legs_rest();
    accept(&mut h, &entry, "entry");
    place(&mut h, &[LONG]);
    assert!(placement(&mut h).0.url.contains("/api/v1/st-orders"));
}

/// A long entry of 20 over a short of 10, sent and accepted.
fn turned() -> Harness {
    let mut h = listed(&short_position());
    place(&mut h, &[FLIP]);
    assert_eq!(
        notices(&h),
        [
            "Your BTCUSDT order turns your position around. The stops and take profits of your \
             old position end with it. KuCoin gets the new stop loss and take profit right after \
             the order fills."
        ]
    );
    let (entry, body) = placement(&mut h);
    assert!(!entry.url.contains("st-orders"), "{}", entry.url);
    assert_eq!(body["size"], "20", "{body}");
    accept(&mut h, &entry, "entry");
    assert_eq!(placements(&h), 0, "not before the entry has filled");
    h
}

fn fill(active: bool, filled: u32) -> String {
    format!(
        r#"{{"code":"200000","data":{{"id":"entry","isActive":{active},"cancelExist":false,"status":"done","size":20,"filledSize":{filled}}}}}"#
    )
}

#[test]
fn an_entry_that_turns_the_position_gets_its_stop_right_after_the_fill() {
    let mut h = turned();
    h.reply("/orders/entry", &fill(true, 12));
    assert_eq!(placements(&h), 0);
    settle(&mut h, 120.0);
    h.reply("/orders/entry", &fill(false, 20));
    settle(&mut h, 30.0);
    for (id, price) in [("leg-stop", "80"), ("leg-target", "120")] {
        let (leg, body) = placement(&mut h);
        assert_eq!(body["closeOrder"], true, "{body}");
        assert_eq!(body["side"], "sell", "{body}");
        assert_eq!(body["stopPrice"], price, "{body}");
        accept(&mut h, &leg, id);
    }
    assert_eq!(done(&h), Some(r#"["entry"]"#));
    assert!(h.failures.is_empty());
}

#[test]
fn a_turned_position_left_without_its_stop_is_told() {
    let mut h = turned();
    h.reply("/orders/entry", &fill(false, 20));
    settle(&mut h, 30.0);
    let (stop, _) = placement(&mut h);
    h.respond(&stop, 200, REFUSED);
    settle(&mut h, 200.0);
    let (target, body) = placement(&mut h);
    assert_eq!(body["stopPrice"], "120", "the take profit still goes out");
    accept(&mut h, &target, "leg-target");
    assert!(
        failed(&h)
            .message
            .contains("Your BTCUSDT order went through, but its stop loss was not placed"),
        "{}",
        failed(&h).message
    );
    assert_eq!(requested(&h, "/orders/entry"), 0);
}

#[test]
fn a_turning_entry_that_filled_only_partly_places_no_stop() {
    let mut h = turned();
    h.reply("/orders/entry", &fill(false, 10));
    settle(&mut h, 200.0);
    assert_eq!(placements(&h), 0);
    assert_eq!(
        notices(&h).last(),
        Some(
            &"Your BTCUSDT order filled only partly, so we did not place its stop loss and take \
              profit. Check your position and its stop."
        )
    );
}

fn leg_row(id: &str, kind: &str, price: &str) -> String {
    WHOLE_STOP
        .replace("whole-stop", id)
        .replace(r#""own""#, &format!(r#""{id}-client""#))
        .replace(r#""stop":"down""#, &format!(r#""stop":"{kind}""#))
        .replace(r#""stopPrice":"80""#, &format!(r#""stopPrice":"{price}""#))
}

/// The price can pass the trigger between the two requests; KuCoin then drops the stop silently.
#[test]
fn a_stop_kucoin_dropped_before_the_fill_is_told_once_if_a_position_is_open() {
    for (held, told) in [(long_position(), 1), (NO_POSITION.to_owned(), 0)] {
        let (mut h, entry, _) = legs_rest();
        accept(&mut h, &entry, "entry");
        h.ws(
            "/contractMarket/advancedOrders",
            &whole_stop_event("cancel").replace("whole-stop", "leg-stop"),
        );
        let stops = Harness::page(&leg_row("leg-target", "up", "120"), 1);
        for _ in 0..12 {
            read_account(&mut h, &stops, &held);
        }
        assert_eq!(
            notices(&h),
            vec![
                "Your BTCUSDT position is still open, but without its stop loss. Check your position \
                 and its stop.";
                told
            ]
        );
    }
}

/// KuCoin's own leg of a limit entry closes that entry's size and takes its sibling along.
#[test]
fn a_position_left_without_a_stop_by_an_attached_leg_is_told() {
    let attached = leg_row("attached", "down", "80")
        .replace(r#""clientOid":"attached-client""#, r#""clientOid":null"#)
        .replace(r#""closeOrder":true"#, r#""closeOrder":false"#)
        .replace(r#""size":0"#, r#""size":10"#)
        .replace(r#""status":"done""#, r#""status":"open""#);
    let ours = attached.replace(r#""clientOid":null"#, r#""clientOid":"ours""#);
    let other = leg_row("other", "down", "70");
    let fitted = ours.replace("ours", "ts-fit-made");
    let message = "Your BTCUSDT stop loss closed only its own size. Your position of 0.01 BTC is still \
                   open without a stop. Check your position and its stop.";
    for (leg, after, told) in [
        (&attached, EMPTY.to_owned(), 1),
        (&attached, Harness::page(&other, 1), 0),
        // One we made smaller, on a position that grew again.
        (&fitted, EMPTY.to_owned(), 1),
        // A stop for part of the position is the trader's own choice.
        (&ours, EMPTY.to_owned(), 0),
    ] {
        let mut h = listed(&long_position());
        read_account(&mut h, &Harness::page(leg, 1), &long_position());
        assert!(h.engine.store().order("attached").is_some());
        h.ws(
            "/contractMarket/advancedOrders",
            &stop_event("triggered", 10).replace("own-stop", "attached"),
        );
        h.ws(
            "/contractMarket/tradeOrders",
            &fired_order_event("filled", 10, 10).replace("own-stop", "attached"),
        );
        for _ in 0..12 {
            read_account(&mut h, &after, &long_position());
        }
        assert_eq!(notices(&h), vec![message; told]);
    }
}

/// TEAL-1560: KuCoin marks such an entry, but shows neither its stop nor its take profit.
#[test]
fn an_entry_whose_stop_kucoin_does_not_show_is_not_edited() {
    let marked = ORDER.replace(r#""price""#, r#""stop":"","stopPriceType":"TP","price""#);
    for (row, refused) in [(marked.as_str(), true), (ORDER, false)] {
        let mut h = Harness::new();
        h.ready();
        read_orders(&mut h, &Harness::page(row, 1), EMPTY);
        h.event(Event::Command(Command::AmendOrder {
            command: 7,
            id: "5cdfc138b21023a909e5ad55".into(),
            price: Some(91.0),
            amount: None,
        }));
        if requested(&h, "/api/v1/contracts/XBTUSDTM") > 0 {
            h.in_band();
        }
        let cancels = requested(&h, "/orders/5cdfc138b21023a909e5ad55");
        assert_eq!(cancels, usize::from(!refused));
        if refused {
            assert_eq!(failed(&h).outcome, Some(Outcome::NotSent));
            assert!(
                failed(&h)
                    .message
                    .contains("KuCoin does not show the stop loss or take profit of this order"),
                "{}",
                failed(&h).message
            );
        }
    }
}

const UNKNOWN_ORDER: &str = r#"{"code":"100001","msg":"error.getOrder.orderNotExist"}"#;

/// Reads the account until the engine sends a request for `path`.
fn read_until(h: &mut Harness, stops: &str, held: &str, path: &str) -> HttpRequest {
    for _ in 0..40 {
        if requested(h, path) > 0 {
            break;
        }
        read_account(h, stops, held);
    }
    h.http(path)
}

fn read_often(h: &mut Harness, stops: &str, held: &str) {
    for _ in 0..40 {
        read_account(h, stops, held);
    }
}

/// The stream can miss how the entry ended, so KuCoin is asked before its legs are cancelled.
#[test]
fn an_entry_that_left_no_position_is_asked_about_before_its_legs_are_cancelled() {
    for (held, order) in [
        (NO_POSITION.to_owned(), LONG),
        // In hedge mode a long says nothing about the short this entry was for.
        (hedged_long(), SHORT),
    ] {
        for (answer, cancelled) in [
            (fill(false, 0), 1),
            (UNKNOWN_ORDER.to_owned(), 1),
            (fill(false, 10), 0),
        ] {
            let (mut h, entry, _) = legs_rest_beside(&held, order);
            accept(&mut h, &entry, "entry");
            let read = read_until(&mut h, EMPTY, &held, "/orders/entry?");
            assert_eq!(read.method, Method::Get);
            read_account(&mut h, EMPTY, &held);
            assert_eq!(requested(&h, "/orders/entry?"), 0, "one question at a time");
            assert_eq!(
                requested(&h, "/orders/leg-"),
                0,
                "nothing before the answer"
            );
            h.respond(&read, 200, &answer);
            for leg in ["/orders/leg-stop", "/orders/leg-target"] {
                assert_eq!(requested(&h, leg), cancelled, "{leg} after {answer}");
            }
            for _ in 0..2 * cancelled {
                let cancel = h.http("/orders/leg-");
                assert_eq!(cancel.method, Method::Delete);
                h.respond(&cancel, 200, CANCELLED);
            }
            read_often(&mut h, EMPTY, &held);
            assert_eq!(requested(&h, "/orders/entry?"), 0, "settled");
            assert_eq!(requested(&h, "/orders/leg-"), 0, "settled");
            assert_eq!(notices(&h), vec![BOTH_CANCELLED; cancelled]);
        }
    }
}

#[test]
fn an_answer_that_does_not_say_how_an_entry_ended_is_asked_for_again() {
    for answer in [
        Some(fill(true, 0)),
        Some(r#"{"code":"200000","data":{"id":"other","isActive":false,"dealSize":0}}"#.into()),
        Some(r#"{"code":"200000","data":{"id":"entry","isActive":false}}"#.into()),
        Some(r#"{"code":"500000","msg":"Internal error"}"#.into()),
        None,
    ] {
        let (mut h, entry, _) = legs_rest();
        accept(&mut h, &entry, "entry");
        let read = read_until(&mut h, EMPTY, NO_POSITION, "/orders/entry?");
        match &answer {
            Some(answer) => h.respond(&read, 200, answer),
            None => unanswered(&mut h, &read),
        }
        assert_eq!(requested(&h, "/orders/leg-"), 0, "kept after {answer:?}");
        let read = read_until(&mut h, EMPTY, NO_POSITION, "/orders/entry?");
        h.respond(&read, 200, &fill(false, 0));
        assert_eq!(requested(&h, "/orders/leg-"), 2);
    }
}

#[test]
fn an_entry_with_a_position_keeps_its_legs_without_a_question() {
    let (mut h, entry, _) = legs_rest();
    accept(&mut h, &entry, "entry");
    read_often(&mut h, EMPTY, &long_position());
    assert_eq!(requested(&h, "/orders/entry?"), 0);
    assert_eq!(requested(&h, "/orders/leg-"), 0);
}

/// Without an answer there is no order ID, and KuCoin may take the entry for a few seconds more.
#[test]
fn an_unanswered_entry_is_looked_up_by_its_client_order_id() {
    for (answer, cancelled) in [
        (UNKNOWN_ORDER.to_owned(), 2),
        (fill(false, 0), 2),
        (fill(false, 10), 0),
    ] {
        let (mut h, entry, client) = legs_rest();
        unanswered(&mut h, &entry);
        let sent = h.now;
        let path = format!("/orders/byClientOid?clientOid={client}");
        let read = read_until(&mut h, EMPTY, NO_POSITION, &path);
        assert!(h.now - sent >= 8_000.0, "asked after {}", h.now - sent);
        assert_eq!(
            requested(&h, "/orders/leg-"),
            0,
            "nothing before the answer"
        );
        h.respond(&read, 200, &answer);
        assert_eq!(requested(&h, "/orders/leg-"), cancelled, "after {answer}");
        assert_eq!(placements(&h), 0, "never sent twice");
    }
}

/// KuCoin may have taken a leg it did not answer for, while its entry was never sent.
#[test]
fn a_leg_that_turns_up_later_is_cancelled_unless_it_protects_a_position() {
    for (held, cancelled) in [(NO_POSITION.to_owned(), 1), (long_position(), 0)] {
        let mut h = listed(NO_POSITION);
        place(&mut h, &[LONG]);
        let (stop, body) = placement(&mut h);
        unanswered(&mut h, &stop);
        settle(&mut h, 200.0);
        let client = body["clientOid"].as_str().unwrap();
        let row = leg_row("late-leg", "down", "80").replace("late-leg-client", client);
        let stops = Harness::page(&row, 1);
        read_often(&mut h, &stops, &held);
        assert_eq!(requested(&h, "/orders/late-leg"), cancelled);
        if cancelled > 0 {
            let cancel = h.http("/orders/late-leg");
            assert_eq!(cancel.method, Method::Delete);
            h.respond(&cancel, 200, CANCELLED);
            read_often(&mut h, EMPTY, &held);
            assert_eq!(requested(&h, "/orders/late-leg"), 0);
        }
        assert!(notices(&h).is_empty());
    }
}

#[test]
fn an_unconfirmed_cancel_of_a_leg_is_told_once_and_sent_again_while_it_is_listed() {
    let (mut h, entry, _) = legs_rest();
    h.respond(&entry, 200, REFUSED);
    settle(&mut h, 200.0);
    let stop = h.http("/orders/leg-stop");
    h.respond(&stop, 200, CANCELLED);
    let stops = Harness::page(&leg_row("leg-target", "up", "120"), 1);
    for _ in 0..3 {
        let cancel = read_until(&mut h, &stops, NO_POSITION, "/orders/leg-target");
        assert_eq!(cancel.method, Method::Delete);
        unanswered(&mut h, &cancel);
        assert_eq!(notices(&h).len(), 1);
    }
    let cancel = read_until(&mut h, &stops, NO_POSITION, "/orders/leg-target");
    h.respond(&cancel, 200, CANCELLED);
    read_often(&mut h, EMPTY, NO_POSITION);
    assert_eq!(requested(&h, "/orders/leg-"), 0);
    assert_eq!(notices(&h).len(), 1);
}
