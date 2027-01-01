//! Every MEXC order carries a margin mode and leverage. They are the account's own: a coin nobody
//! has read yet is read first, and without an answer nothing is sent (TEAL-1489).
mod support;
use safe_cex_engine::model::PlaceOrderOpts;
use safe_cex_engine::{
    Action, Command, Event, HttpRequest, Method, Notice, Outcome, Response, TimerId, VenueError,
};
use serde_json::{Value, json};
use support::*;

const ISOLATED: &str = r#"{"success":true,"code":0,"data":[{"positionType":1,"leverage":5,"openType":1},{"positionType":2,"leverage":8,"openType":1}]}"#;
const RESTING: &str = r#"{"channel":"push.personal.order","data":{"orderId":"resting","symbol":"BTC_USDT","side":1,"orderType":1,"vol":60,"dealVol":0,"price":59000,"state":2}}"#;
const NOW: f64 = 1_000.;

/// An account whose reads have landed, with `positions`; no coin's setting was read.
fn unread(positions: &str) -> TestEngine {
    unread_with(MARKETS, positions)
}
fn unread_with(markets: &str, positions: &str) -> TestEngine {
    let (mut e, socket, reads, ..) = private_start(markets, false);
    for r in reads {
        let rows = if r.url.contains("open_positions") {
            positions
        } else {
            "[]"
        };
        let body = format!(r#"{{"success":true,"code":0,"data":{rows}}}"#);
        response(&mut e, &r, &body);
    }
    ws(&mut e, socket, RESTING);
    e.drain_actions().for_each(drop);
    e
}
fn order(side: &str) -> PlaceOrderOpts {
    let order = json!({"symbol":"BTCUSDT","type":"limit","side":side,"amount":60,"price":59000});
    serde_json::from_value(order).unwrap()
}
fn place(command: u32, orders: Vec<PlaceOrderOpts>) -> Command {
    Command::PlaceOrders { command, orders }
}
fn act(e: &mut TestEngine, now: f64, command: Command) -> Vec<Action> {
    e.handle(now, Event::Command(command));
    prepared(e, now)
}
fn answer(e: &mut TestEngine, now: f64, r: &HttpRequest, status: u16, body: &str) -> Vec<Action> {
    let response = Response {
        status,
        headers: "",
        body,
    };
    let request = r.id;
    e.handle(now, Event::HttpResponse { request, response });
    prepared(e, now)
}
fn http(actions: &[Action]) -> Vec<HttpRequest> {
    let http = actions.iter().filter_map(|a| match a {
        Action::Http(r) => Some(r.clone()),
        _ => None,
    });
    http.collect()
}
/// The one request that went out, which asks for BTC's setting.
fn setting_read(actions: &[Action]) -> HttpRequest {
    let mut sent = http(actions);
    assert_eq!(sent.len(), 1, "{sent:?}");
    let read = sent.remove(0);
    assert_eq!(read.method, Method::Get);
    let path = "/api/v1/private/position/leverage?symbol=BTC_USDT";
    assert!(read.url.ends_with(path), "{}", read.url);
    read
}
fn write(actions: &[Action], path: &str) -> Value {
    let sent = http(actions);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].url.ends_with(path), "{}", sent[0].url);
    serde_json::from_str(sent[0].body.as_deref().unwrap()).unwrap()
}
fn refusal(actions: &[Action], id: u32) -> Option<VenueError> {
    actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { command, error }) if *command == id => {
            Some(error.clone())
        }
        _ => None,
    })
}
fn setting_timer(actions: &[Action]) -> TimerId {
    let timer = actions.iter().find_map(|a| match a {
        Action::SetTimer { timer, at_ms } if *at_ms == NOW + 5_000. => Some(*timer),
        _ => None,
    });
    timer.expect("the wait has an end")
}

#[test]
fn the_first_order_on_a_coin_goes_out_with_the_accounts_own_mode_and_leverage() {
    for (side, leverage) in [("buy", 5.), ("sell", 8.)] {
        let mut e = unread("[]");
        let read = setting_read(&act(&mut e, NOW, place(1, vec![order(side)])));
        let sent = answer(&mut e, NOW + 100., &read, 200, ISOLATED);
        let body = write(&sent, "/api/v1/private/order/submit");
        assert_eq!(body["openType"], 1, "{side}");
        assert_eq!(body["leverage"], leverage, "{side}");
        // The coin is known now.
        let done = json!({"success":true,"code":0,"data":"placed"}).to_string();
        answer(&mut e, NOW + 200., &http(&sent)[0], 200, &done);
        let next = act(&mut e, NOW + 2_000., place(2, vec![order(side)]));
        let body = write(&next, "/api/v1/private/order/submit");
        assert_eq!(body["leverage"], leverage, "{side}");
    }
}

#[test]
fn a_batch_reads_its_coin_once_before_any_of_it_goes_out() {
    let mut e = unread("[]");
    let both = place(1, vec![order("buy"), order("sell")]);
    let read = setting_read(&act(&mut e, NOW, both));
    let sent = answer(&mut e, NOW + 100., &read, 200, ISOLATED);
    let rows = write(&sent, "/api/v1/private/order/submit_batch");
    let carried = |i: usize| (rows[i]["openType"].clone(), rows[i]["leverage"].clone());
    assert_eq!(carried(0), (json!(1), json!(5.)));
    assert_eq!(carried(1), (json!(1), json!(8.)));
}

#[test]
fn an_order_is_refused_when_its_setting_cannot_be_read() {
    for (status, body) in [
        (503, "down"),
        (200, "not json"),
        (200, r#"{"success":false,"code":510,"message":"busy"}"#),
        (200, r#"{"success":true,"code":0,"data":[]}"#),
        (
            200,
            r#"{"success":true,"code":0,"data":[{"positionType":1,"leverage":5,"openType":0}]}"#,
        ),
    ] {
        let mut e = unread("[]");
        let read = setting_read(&act(&mut e, NOW, place(1, vec![order("buy")])));
        let ended = answer(&mut e, NOW + 100., &read, status, body);
        let error = refusal(&ended, 1).expect("the trader is told");
        assert_eq!(error.message, "The order wasn't sent. Please try again.");
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{status} {body}");
        assert!(http(&ended).is_empty());
    }
}

#[test]
fn a_slow_read_ends_the_order_and_its_late_answer_sends_nothing() {
    let mut e = unread("[]");
    let started = act(&mut e, NOW, place(1, vec![order("buy")]));
    let (read, timer) = (setting_read(&started), setting_timer(&started));
    let due = NOW + 5_000.;
    e.handle(due, Event::TimerFired { timer });
    let ended = prepared(&mut e, due);
    let error = refusal(&ended, 1).expect("the trader is told");
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(http(&ended).is_empty());
    let late = answer(&mut e, due + 100., &read, 200, ISOLATED);
    assert!(http(&late).is_empty() && refusal(&late, 1).is_none());
}

#[test]
fn an_edit_cancels_nothing_before_the_setting_is_read() {
    let amend = || Command::AmendOrder {
        command: 1,
        id: "resting".into(),
        price: Some(58_000.),
        amount: None,
    };
    let mut e = unread("[]");
    let read = setting_read(&act(&mut e, NOW, amend()));
    let sent = http(&answer(&mut e, NOW + 100., &read, 200, ISOLATED));
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].url.ends_with("/api/v1/private/order/cancel"));

    let mut e = unread("[]");
    let read = setting_read(&act(&mut e, NOW, amend()));
    let ended = answer(&mut e, NOW + 100., &read, 503, "down");
    let error = refusal(&ended, 1).expect("the trader is told");
    assert_eq!(error.message, "The change wasn't sent. Please try again.");
    assert!(http(&ended).is_empty());
    assert!(e.store().order("resting").is_some());
}

#[test]
fn a_leverage_change_keeps_the_mode_the_account_has() {
    let mut e = unread("[]");
    let change = Command::SetLeverage {
        command: 1,
        symbol: "BTCUSDT".into(),
        leverage: 7.,
        side: Some(safe_cex_engine::model::PositionSide::Long),
    };
    let read = setting_read(&act(&mut e, NOW, change));
    let sent = answer(&mut e, NOW + 100., &read, 200, ISOLATED);
    let body = write(&sent, "/api/v1/private/position/change_leverage");
    assert_eq!(body["openType"], 1);
    assert_eq!(body["leverage"], 7.);
}

/// A position names the mode and leverage itself, so a close never waits for a read. One-way has
/// one leverage for both directions.
#[test]
fn an_order_on_a_coin_with_a_position_needs_no_read() {
    let long = r#"[{"positionId":"p","symbol":"BTC_USDT","positionType":1,"positionMode":2,"holdVol":60,"holdAvgPrice":60000,"leverage":10,"openType":1}]"#;
    let close = PlaceOrderOpts {
        reduce_only: Some(true),
        ..order("sell")
    };
    for order in [close, order("buy"), order("sell")] {
        let mut e = unread(long);
        let sent = act(&mut e, NOW, place(1, vec![order]));
        let body = write(&sent, "/api/v1/private/order/submit");
        assert_eq!(body["openType"], 1);
        assert_eq!(body["leverage"], 10.);
    }
}

/// Hedge mode: a long position names the long side only, so an order that opens a short reads.
const HEDGED_LONG: &str = r#"[{"positionId":"p","symbol":"BTC_USDT","positionType":1,"positionMode":1,"holdVol":60,"holdAvgPrice":60000,"leverage":10,"openType":1}]"#;
fn hedged(positions: &str) -> TestEngine {
    let mut e = unread(positions);
    e.store_mut().set_hedged(true);
    e
}
fn close_long() -> PlaceOrderOpts {
    PlaceOrderOpts {
        reduce_only: Some(true),
        ..order("sell")
    }
}

#[test]
fn getting_out_goes_ahead_of_an_order_that_waits_for_its_setting() {
    let stop: PlaceOrderOpts = serde_json::from_value(
        json!({"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":60,"price":55000}),
    )
    .unwrap();
    let cancel = Command::CancelOrders {
        command: 2,
        ids: vec!["resting".into()],
    };
    for out in [place(2, vec![close_long()]), place(2, vec![stop]), cancel] {
        let mut e = hedged(HEDGED_LONG);
        let read = setting_read(&act(&mut e, NOW, place(1, vec![order("sell")])));
        let first = http(&act(&mut e, NOW + 10., out));
        assert_eq!(first.len(), 1, "it goes out while the read runs: {first:?}");
        assert_eq!(first[0].method, Method::Post);

        // The order that waited follows, with the account's own setting.
        let done = json!({"success":true,"code":0,"data":"done"}).to_string();
        let mut later = http(&answer(&mut e, NOW + 100., &read, 200, ISOLATED));
        assert!(later.is_empty(), "one write at a time: {later:?}");
        let out = answer(&mut e, NOW + 200., &first[0], 200, &done);
        later.extend(http(&out));
        for action in &out {
            if let Action::SetTimer { timer, at_ms } = action
                && *at_ms < NOW + 1_000.
            {
                e.handle(*at_ms, Event::TimerFired { timer: *timer });
                later.extend(http(&prepared(&mut e, *at_ms)));
            }
        }
        let opening = later.iter().find(|r| r.url.ends_with("/order/submit"));
        let body: Value = serde_json::from_str(opening.unwrap().body.as_deref().unwrap()).unwrap();
        assert_eq!((&body["side"], &body["leverage"]), (&json!(3), &json!(8.)));
    }
}

#[test]
fn another_opening_order_keeps_its_place_behind_one_that_waits() {
    let mut e = hedged(HEDGED_LONG);
    setting_read(&act(&mut e, NOW, place(1, vec![order("sell")])));
    // The long side is known, but it opens.
    let next = act(&mut e, NOW + 10., place(2, vec![order("buy")]));
    assert!(http(&next).is_empty());
}

/// Getting out never waits. An order that only reduces can take no more than the position of that
/// moment, so what waited still opens afterwards: twice the long, sold first, doesn't end flat.
#[test]
fn an_oversized_close_ahead_of_a_waiting_opening_closes_only_what_is_open() {
    let mut e = hedged(HEDGED_LONG);
    let read = setting_read(&act(&mut e, NOW, place(1, vec![order("sell")])));
    assert!(http(&act(&mut e, NOW + 5., place(2, vec![order("buy")]))).is_empty());
    let twice = PlaceOrderOpts {
        amount: 120.,
        ..close_long()
    };
    let close = act(&mut e, NOW + 10., place(3, vec![twice]));
    assert_eq!(write(&close, "/order/submit")["side"], 4);
    let late = answer(&mut e, NOW + 100., &read, 200, ISOLATED);
    let mut sent = settle(&mut e, NOW + 100., close);
    sent.extend(settle(&mut e, NOW + 100., late));
    let side = |r: &HttpRequest| -> Value {
        serde_json::from_str::<Value>(r.body.as_deref().unwrap()).unwrap()["side"].clone()
    };
    let submits: Vec<_> = (sent.iter().filter(|r| r.url.ends_with("/submit")))
        .map(side)
        .collect();
    assert_eq!(submits, [json!(4), json!(3), json!(1)]);
}

fn cancel_all(command: u32, symbol: &str) -> Command {
    Command::CancelSymbolOrders {
        command,
        symbol: symbol.into(),
    }
}
fn urls(actions: &[Action]) -> Vec<String> {
    http(actions).into_iter().map(|r| r.url).collect()
}
/// Answers every request and fires every short timer; returns all that was sent.
fn settle(e: &mut TestEngine, now: f64, first: Vec<Action>) -> Vec<HttpRequest> {
    let (mut sent, mut actions) = (vec![], first);
    while !actions.is_empty() {
        let mut next = vec![];
        for action in actions {
            match action {
                Action::Http(r) => {
                    let body = if r.url.contains("/position/leverage") {
                        ISOLATED
                    } else {
                        r#"{"success":true,"code":0,"data":"done"}"#
                    };
                    next.extend(answer(e, now, &r, 200, body));
                    sent.push(r);
                }
                Action::SetTimer { timer, at_ms } if at_ms <= now + 1_000. => {
                    e.handle(at_ms.max(now), Event::TimerFired { timer });
                    next.extend(prepared(e, at_ms.max(now)));
                }
                _ => {}
            }
        }
        actions = next;
    }
    sent
}
fn opens(sent: &[HttpRequest]) -> bool {
    sent.iter().any(|r| {
        r.url.contains("/order/submit") && !r.body.as_deref().unwrap().contains("reduceOnly")
    })
}
const CANCELLED: &str = "The order wasn’t sent because you cancelled the orders.";

#[test]
fn cancelling_everything_drops_an_opening_order_that_waits() {
    let market = PlaceOrderOpts {
        kind: safe_cex_engine::model::OrderType::Market,
        price: None,
        ..order("buy")
    };
    for opening in [order("buy"), market] {
        for symbol in ["BTCUSDT", ""] {
            let mut e = unread("[]");
            let read = setting_read(&act(&mut e, NOW, place(1, vec![opening.clone()])));
            let out = act(&mut e, NOW + 10., cancel_all(2, symbol));
            let error = refusal(&out, 1).expect("the trader is told at once");
            assert_eq!(error.message, CANCELLED);
            assert_eq!(error.outcome, Some(Outcome::NotSent));
            // The cancel waits for nothing.
            if !symbol.is_empty() {
                let urls = urls(&out);
                assert!(urls.iter().any(|url| url.contains("cancel")), "{urls:?}");
            }
            let mut sent = settle(&mut e, NOW + 20., out);
            let late = answer(&mut e, NOW + 100., &read, 200, ISOLATED);
            sent.extend(settle(&mut e, NOW + 100., late));
            assert!(!opens(&sent));
        }
    }
}

#[test]
fn a_batch_keeps_what_closes_when_its_openings_are_cancelled() {
    let mut e = hedged(HEDGED_LONG);
    let both = place(1, vec![order("sell"), close_long()]);
    setting_read(&act(&mut e, NOW, both));
    let out = act(&mut e, NOW + 10., cancel_all(2, "BTCUSDT"));
    let sent = settle(&mut e, NOW + 10., out);
    let closes: Vec<_> = sent.iter().filter(|r| r.url.contains("submit")).collect();
    assert_eq!(closes.len(), 1, "the close alone");
    let rows: Value = serde_json::from_str(closes[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(rows.as_array().map_or(0, Vec::len), 1);
    assert!(!opens(&sent));
}

#[test]
fn a_close_behind_the_order_being_sent_still_goes_out() {
    let mut e = hedged(HEDGED_LONG);
    let first = http(&act(&mut e, NOW, place(1, vec![order("buy")]))).remove(0);
    assert!(http(&act(&mut e, NOW + 5., place(2, vec![close_long()]))).is_empty());
    let out = act(&mut e, NOW + 10., cancel_all(3, "BTCUSDT"));
    assert!(refusal(&out, 2).is_none());
    let mut sent = settle(&mut e, NOW + 10., out);
    let placed = r#"{"success":true,"code":0,"data":"placed"}"#;
    let out = answer(&mut e, NOW + 100., &first, 200, placed);
    sent.extend(settle(&mut e, NOW + 100., out));
    let closes = |r: &HttpRequest| r.url.ends_with("/submit");
    assert_eq!(sent.iter().filter(|r| closes(r)).count(), 1, "{sent:?}");
    assert!(!opens(&sent));
}

#[test]
fn another_coins_order_keeps_waiting_and_goes_out() {
    let row = MARKETS.split_once('[').unwrap().1.trim_end_matches("]}");
    let eth = row.replace("BTC", "ETH");
    let mut e = unread_with(&MARKETS.replace(row, &format!("{row},{eth}")), "[]");
    let eth = PlaceOrderOpts {
        symbol: "ETHUSDT".into(),
        ..order("buy")
    };
    let first = act(&mut e, NOW, place(1, vec![order("buy")]));
    let second = act(&mut e, NOW + 5., place(3, vec![eth]));
    assert!(http(&second).is_empty());
    drop(first);
    let out = act(&mut e, NOW + 10., cancel_all(2, "BTCUSDT"));
    assert!(refusal(&out, 1).is_some() && refusal(&out, 3).is_none());
    let sent = settle(&mut e, NOW + 10., out);
    let submits: Vec<_> = sent.iter().filter(|r| r.url.ends_with("/submit")).collect();
    assert_eq!(submits.len(), 1);
    assert!(submits[0].body.as_deref().unwrap().contains("ETH_USDT"));
}

#[test]
fn an_edit_that_waits_is_dropped_and_its_order_cancelled() {
    let mut e = unread("[]");
    let amend = Command::AmendOrder {
        command: 1,
        id: "resting".into(),
        price: Some(58_000.),
        amount: None,
    };
    setting_read(&act(&mut e, NOW, amend));
    let out = act(&mut e, NOW + 10., cancel_all(2, "BTCUSDT"));
    let error = refusal(&out, 1).expect("the trader is told");
    assert_eq!(
        error.message,
        "The change wasn’t sent because you cancelled the orders."
    );
    let sent = settle(&mut e, NOW + 10., out);
    assert!(sent.iter().any(|r| r.url.contains("cancel")) && !opens(&sent));
}

#[test]
fn an_order_already_sent_is_cancelled_as_before() {
    let mut e = unread("[]");
    let read = setting_read(&act(&mut e, NOW, place(1, vec![order("buy")])));
    let sent = http(&answer(&mut e, NOW + 100., &read, 200, ISOLATED)).remove(0);
    let out = act(&mut e, NOW + 110., cancel_all(2, "BTCUSDT"));
    assert!(refusal(&out, 1).is_none());
    settle(&mut e, NOW + 110., out);
    let placed = r#"{"success":true,"code":0,"data":"placed"}"#;
    let out = answer(&mut e, NOW + 200., &sent, 200, placed);
    let later = settle(&mut e, NOW + 200., out);
    let whole = |r: &HttpRequest| r.url.ends_with("/order/cancel_all");
    assert!(later.iter().any(whole), "it ends with the coin's orders");
}

#[test]
fn an_order_placed_after_the_cancel_still_goes_out() {
    let mut e = unread("[]");
    let out = act(&mut e, NOW, cancel_all(1, "BTCUSDT"));
    let later = act(&mut e, NOW + 5., place(2, vec![order("buy")]));
    assert!(refusal(&later, 2).is_none());
    let mut sent = settle(&mut e, NOW + 10., later);
    sent.extend(settle(&mut e, NOW + 10., out));
    assert!(opens(&sent));
}

#[test]
fn hedge_mode_never_takes_one_sides_leverage_for_the_other() {
    let long_only =
        r#"{"success":true,"code":0,"data":[{"positionType":1,"leverage":5,"openType":1}]}"#;
    let mut e = hedged("[]");
    let read = setting_read(&act(&mut e, NOW, place(1, vec![order("sell")])));
    // The short side is still unknown, so it is asked for once more, and then refused.
    let again = setting_read(&answer(&mut e, NOW + 100., &read, 200, long_only));
    let ended = answer(&mut e, NOW + 200., &again, 200, long_only);
    assert!(http(&ended).is_empty());
    let error = refusal(&ended, 1).expect("the trader is told");
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    let sent = act(&mut e, NOW + 300., place(2, vec![order("buy")]));
    assert_eq!(write(&sent, "/api/v1/private/order/submit")["leverage"], 5.);
}

#[test]
fn a_coin_shows_no_margin_mode_or_leverage_until_it_is_read() {
    let mut e = unread("[]");
    let mode = |e: &TestEngine| e.store().setting("BTCUSDT").unwrap().margin_type;
    assert_eq!(mode(&e), None);
    let leverage = |e: &TestEngine| e.store().setting("BTCUSDT").unwrap().leverage;
    assert!(leverage(&e).is_nan(), "20x was never read");
    let read = setting_read(&act(&mut e, NOW, place(1, vec![order("buy")])));
    answer(&mut e, NOW + 100., &read, 200, ISOLATED);
    assert_eq!(mode(&e), Some(safe_cex_engine::model::MarginType::Isolated));
    assert!(leverage(&e).is_finite());
    // A position names its own side; the other one is still a guess.
    assert!(leverage(&hedged(HEDGED_LONG)).is_nan());
    let oneway = HEDGED_LONG.replace(r#""positionMode":1"#, r#""positionMode":2"#);
    let e = unread(&oneway);
    assert!(mode(&e).is_some() && leverage(&e) == 10.);
}
