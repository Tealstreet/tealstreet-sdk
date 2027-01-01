//! A classic entry's price or size edit does not name its stop loss and take profit. Bitget
//! documents them as kept, so the new order is read back: one that is gone is set again, or goes
//! on the position if the order has filled, and the trader is told.
mod support;
use safe_cex_engine::model::*;
use safe_cex_engine::{Command, HttpRequest, Method, Outcome};
use serde_json::{Value, json};
use support::*;

const LIST: &str = "/orders-pending?symbol=BTCUSDT&productType=usdt-futures&orderId=2";
const DETAIL: &str = "/detail?symbol=BTCUSDT&productType=usdt-futures&orderId=2";
/// Bitget's own clock: it took the edit at 1000, and a plan of these tests is from 2000.
const TAKEN: &str = r#"{"code":"00000","requestTime":1000,"data":{"orderId":"2"}}"#;
const PLANS: &str =
    "/orders-plan-pending?symbol=BTCUSDT&productType=usdt-futures&planType=profit_loss";

fn row(id: &str, more: Value) -> Value {
    let mut row = json!({
        "orderId":id,"symbol":"BTCUSDT","size":"2","baseVolume":"0","price":"95",
        "side":"buy","orderType":"limit","status":"live"
    });
    for (key, value) in more.as_object().unwrap() {
        row[key] = value.clone();
    }
    row
}

fn stops(stop_loss: &str, take_profit: &str) -> Value {
    json!({"presetStopLossPrice":stop_loss,"presetStopSurplusPrice":take_profit})
}

fn with(mut row: Value, more: Value) -> Value {
    for (key, value) in more.as_object().unwrap() {
        row[key] = value.clone();
    }
    row
}

fn stream(h: &mut Harness, row: Value) {
    h.private_message(&json!({"arg":{"channel":"orders"},"data":[row]}).to_string());
}

/// An entry with these, whose edit to 95 Bitget took as order 2.
fn edited(presets: Value) -> Harness {
    let mut h = Harness::classic();
    stream(&mut h, with(row("1", presets), json!({"price":"90"})));
    h.requests.clear();
    h.events.clear();
    h.command(Command::AmendOrder {
        command: 7,
        id: "1".into(),
        price: Some(95.0),
        amount: None,
    });
    let modify = h.take("/modify-order");
    assert!(!modify.body.as_deref().unwrap().contains("Preset"));
    h.reply(modify.id, 200, TAKEN);
    assert!(h.done.is_empty());
    h
}

fn listed(h: &mut Harness, rows: Vec<Value>) {
    let read = h.take(LIST);
    assert_eq!((read.method, read.timeout_ms), (Method::Get, Some(2_000)));
    let body = json!({"code":"00000","data":{"entrustedList":rows}}).to_string();
    h.reply(read.id, 200, &body);
}

fn detail(h: &mut Harness, state: &str, filled: &str, presets: Value) {
    let order = with(
        row("2", presets),
        json!({"state":state,"status":state,"baseVolume":filled}),
    );
    h.respond(
        DETAIL,
        200,
        &json!({"code":"00000","data":order}).to_string(),
    );
}

fn plans(h: &mut Harness, rows: Vec<Value>) {
    let body = json!({"code":"00000","data":{"entrustedList":rows}}).to_string();
    h.respond(PLANS, 200, &body);
}

fn plan(kind: &str, price: &str) -> Value {
    json!({"orderId":"9","symbol":"BTCUSDT","size":"2","planType":kind,"triggerPrice":price,
        "side":"sell","holdSide":"buy","posSide":"net","planStatus":"live","orderType":"market","cTime":"2000"})
}

fn write(h: &mut Harness, path: &str) -> (HttpRequest, Value) {
    let request = h.take(path);
    let body = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    (request, body)
}

fn accept(h: &mut Harness, request: &HttpRequest, id: &str) {
    let body = json!({"code":"00000","data":{"orderId":id}}).to_string();
    h.reply(request.id, 200, &body);
}

fn refuse(h: &mut Harness, request: &HttpRequest) {
    h.reply(
        request.id,
        200,
        r#"{"code":"40017","msg":"refused","data":null}"#,
    );
}

/// The command ended well, and `said` is the one thing the trader was told.
fn told(h: &Harness, said: Option<&str>) {
    assert_eq!(h.done, [(7, Ok(r#"["2"]"#.to_owned()))]);
    let notices: Vec<_> = (h.events.iter())
        .filter(|event| event.code == "order.partially_filled")
        .map(|event| event.message.as_str())
        .collect();
    assert_eq!(notices, said.into_iter().collect::<Vec<_>>());
    wrote_nothing_more(h);
}

/// The command ended with this error, and nothing else was said.
fn failed(h: &Harness, said: &str) {
    let [(7, Err(error))] = h.done.as_slice() else {
        panic!("{:?}", h.done);
    };
    assert!(error.contains(said), "{error}");
    assert!(!h.events.iter().any(|e| e.code == "order.partially_filled"));
    wrote_nothing_more(h);
}

fn wrote_nothing_more(h: &Harness) {
    assert!(!h.requests.iter().any(|r| r.method == Method::Post));
}

/// How often it was counted, and as what: no account data goes with it.
fn counted(h: &Harness) -> Vec<String> {
    (h.events.iter())
        .filter(|event| event.code == "bitget.edit.stop_dropped")
        .map(|event| format!("{:?}", event.fields))
        .collect()
}

fn count(result: &str) -> String {
    format!(
        "{:?}",
        vec![("result", safe_cex_engine::log::Value::from(result))]
    )
}

#[test]
fn stops_that_are_still_there_say_nothing() {
    let mut h = edited(stops("80", "120"));
    listed(&mut h, vec![row("2", stops("80", "120"))]);
    told(&h, None);
    assert!(counted(&h).is_empty());
}

#[test]
fn an_entry_without_any_is_not_read_back() {
    let mut h = Harness::classic();
    stream(&mut h, with(row("1", stops("", "")), json!({"price":"90"})));
    h.requests.clear();
    h.command(Command::AmendOrder {
        command: 7,
        id: "1".into(),
        price: Some(95.0),
        amount: None,
    });
    let (modify, _) = write(&mut h, "/modify-order");
    accept(&mut h, &modify, "2");
    assert!(h.done[0].1.is_ok());
    assert!(!h.requests.iter().any(|r| r.url.contains(LIST)));
}

#[test]
fn a_dropped_stop_is_set_again_with_the_take_profit_and_read_once_more() {
    let mut h = edited(stops("80", "120"));
    listed(&mut h, vec![row("2", stops("", "120"))]);
    let (modify, body) = write(&mut h, "/modify-order");
    assert_eq!(body["orderId"], "2");
    assert_eq!(body["newPresetStopLossPrice"], "80");
    assert_eq!(body["newPresetStopSurplusPrice"], "120");
    assert!(body.get("newPrice").is_none() && body.get("newSize").is_none());
    accept(&mut h, &modify, "2");
    assert!(h.done.is_empty());
    listed(&mut h, vec![row("2", stops("80", "120"))]);
    told(
        &h,
        Some(
            "Your BTCUSDT order was changed. Bitget dropped its stop loss at 80 with the change, so we set it again.",
        ),
    );
    assert_eq!(counted(&h), [count("present")]);
    let store = h.engine.store();
    assert_eq!(store.order("2").unwrap().stop_loss, Some(80.0));
    let leg = store.order("2__stop_loss").unwrap();
    assert_eq!((leg.status, leg.price), (OrderStatus::Open, 80.0));
}

#[test]
fn both_dropped_are_both_set_again() {
    let mut h = edited(stops("80", "120"));
    // Bitget's own message of the new order comes first and names neither.
    stream(&mut h, row("2", stops("", "")));
    listed(&mut h, vec![row("2", stops("", ""))]);
    let (modify, body) = write(&mut h, "/modify-order");
    assert_eq!(body["newPresetStopLossPrice"], "80");
    assert_eq!(body["newPresetStopSurplusPrice"], "120");
    accept(&mut h, &modify, "2");
    listed(&mut h, vec![row("2", stops("80", "120"))]);
    told(
        &h,
        Some(
            "Your BTCUSDT order was changed. Bitget dropped its stop loss at 80 and take profit at 120 with the change, so we set them again.",
        ),
    );
    for id in ["2__stop_loss", "2__take_profit"] {
        assert_eq!(
            h.engine.store().order(id).unwrap().status,
            OrderStatus::Open
        );
    }
}

#[test]
fn a_stop_still_missing_after_that_is_told() {
    let mut h = edited(stops("80", ""));
    listed(&mut h, vec![row("2", stops("", ""))]);
    let (modify, body) = write(&mut h, "/modify-order");
    assert!(body.get("newPresetStopSurplusPrice").is_none());
    accept(&mut h, &modify, "2");
    listed(&mut h, vec![row("2", stops("", ""))]);
    told(
        &h,
        Some(
            "Your BTCUSDT order was changed, but Bitget dropped its stop loss at 80, and we couldn’t set it again. Please add it now.",
        ),
    );
    assert_eq!(counted(&h), [count("absent")]);
}

#[test]
fn a_refusal_to_set_it_again_is_told_if_the_order_still_rests() {
    let mut h = edited(stops("80", ""));
    listed(&mut h, vec![row("2", stops("", ""))]);
    let (modify, _) = write(&mut h, "/modify-order");
    refuse(&mut h, &modify);
    detail(&mut h, "live", "0", stops("", ""));
    told(&h, Some(NOT_SET));
    assert_eq!(counted(&h), [count("absent")]);
}

#[test]
fn no_answer_to_setting_it_again_is_never_sent_twice() {
    let mut h = edited(stops("80", ""));
    listed(&mut h, vec![row("2", stops("", ""))]);
    let (modify, _) = write(&mut h, "/modify-order");
    h.reply(modify.id, 503, "busy");
    let said = "we couldn’t confirm that it went back. Check your open orders and position";
    failed(&h, said);
    assert_eq!(h.failures[0].outcome, Some(Outcome::Unknown));
}

#[test]
fn a_stop_the_trader_removed_is_not_put_back() {
    let mut h = edited(stops("80", "120"));
    stream(&mut h, row("2", stops("80", "120")));
    stream(&mut h, row("2", stops("", "120")));
    listed(&mut h, vec![row("2", stops("", "120"))]);
    told(&h, Some(WENT_AWAY));
    assert!(counted(&h).is_empty());
}

#[test]
fn a_stop_the_trader_removed_while_the_edit_was_out_is_not_expected() {
    let mut h = Harness::classic();
    stream(
        &mut h,
        with(row("1", stops("80", "120")), json!({"price":"90"})),
    );
    h.requests.clear();
    h.command(Command::AmendOrder {
        command: 7,
        id: "1".into(),
        price: Some(95.0),
        amount: None,
    });
    let (modify, _) = write(&mut h, "/modify-order");
    stream(
        &mut h,
        with(row("1", stops("", "120")), json!({"price":"90"})),
    );
    accept(&mut h, &modify, "2");
    listed(&mut h, vec![row("2", stops("", "120"))]);
    told(&h, None);
}

#[test]
fn a_stop_the_trader_moved_stays_where_it_is() {
    let mut h = edited(stops("80", "120"));
    listed(&mut h, vec![row("2", stops("85", "120"))]);
    told(&h, None);
    let store = h.engine.store();
    assert_eq!(store.order("2__stop_loss").unwrap().price, 85.0);
}

#[test]
fn a_dropped_stop_of_an_order_that_has_filled_goes_on_the_position() {
    let mut h = edited(stops("80", "120"));
    listed(&mut h, vec![]);
    detail(&mut h, "filled", "2", stops("", "120"));
    plans(&mut h, vec![plan("profit_plan", "120")]);
    let (place, body) = write(&mut h, "/place-tpsl-order");
    assert_eq!(body["planType"], "loss_plan");
    assert_eq!(body["triggerPrice"], "80");
    assert_eq!(body["holdSide"], "buy");
    // The position known here is 1: the fill is not in it yet.
    assert_eq!(body["size"], "2");
    accept(&mut h, &place, "50");
    told(
        &h,
        Some(
            "Your BTCUSDT order was changed, and 2 BTC of it has filled. Bitget dropped its stop loss at 80 with the change, so we placed it on your position for that size.",
        ),
    );
    assert_eq!(counted(&h), [count("present")]);
}

#[test]
fn an_order_that_fills_before_its_stop_is_set_again_gets_it_on_the_position() {
    let mut h = edited(stops("80", ""));
    listed(&mut h, vec![row("2", stops("", ""))]);
    let (modify, _) = write(&mut h, "/modify-order");
    refuse(&mut h, &modify);
    detail(&mut h, "filled", "2", stops("", ""));
    plans(&mut h, vec![]);
    let (place, _) = write(&mut h, "/place-tpsl-order");
    accept(&mut h, &place, "50");
    told(&h, Some(ON_POSITION));
    assert_eq!(counted(&h), [count("present")]);
}

#[test]
fn a_refused_position_stop_is_told_at_once() {
    let mut h = edited(stops("80", ""));
    listed(&mut h, vec![]);
    detail(&mut h, "filled", "2", stops("", ""));
    plans(&mut h, vec![]);
    let (place, _) = write(&mut h, "/place-tpsl-order");
    refuse(&mut h, &place);
    told(&h, Some(NOT_SET));
}

#[test]
fn only_the_one_that_was_not_placed_is_named() {
    let mut h = edited(stops("80", "120"));
    listed(&mut h, vec![]);
    detail(&mut h, "filled", "2", stops("", ""));
    plans(&mut h, vec![]);
    let (place, _) = write(&mut h, "/place-tpsl-order");
    accept(&mut h, &place, "50");
    let (place, body) = write(&mut h, "/place-tpsl-order");
    assert_eq!(body["planType"], "profit_plan");
    refuse(&mut h, &place);
    told(
        &h,
        Some(
            "Your BTCUSDT order was changed, but Bitget dropped its take profit at 120, and we couldn’t set it again. Please add it now.",
        ),
    );
}

#[test]
fn what_had_filled_of_a_resting_order_gets_its_own_stop() {
    let mut h = edited(stops("80", ""));
    let partly = |presets| with(row("2", presets), json!({"baseVolume":"0.5"}));
    listed(&mut h, vec![partly(stops("", ""))]);
    let (modify, _) = write(&mut h, "/modify-order");
    accept(&mut h, &modify, "2");
    listed(&mut h, vec![partly(stops("80", ""))]);
    plans(&mut h, vec![]);
    let (place, body) = write(&mut h, "/place-tpsl-order");
    assert_eq!(body["size"], "0.5");
    accept(&mut h, &place, "50");
    told(
        &h,
        Some(
            "Your BTCUSDT order was changed, and 0.5 BTC of it has filled. Bitget dropped its stop loss at 80 with the change, so we placed it on your position for that size.",
        ),
    );
}

#[test]
fn a_position_that_has_the_stop_gets_no_second_one() {
    let mut h = edited(stops("80", ""));
    listed(&mut h, vec![]);
    // Nothing in the detail says what it carried: not known is not dropped.
    detail(&mut h, "filled", "2", json!({}));
    plans(&mut h, vec![plan("loss_plan", "80")]);
    told(&h, None);
}

#[test]
fn a_filled_order_that_does_not_say_is_told_and_not_guessed() {
    let mut h = edited(stops("80", ""));
    listed(&mut h, vec![]);
    detail(&mut h, "filled", "2", json!({}));
    plans(&mut h, vec![]);
    told(&h, Some(UNCONFIRMED));
    assert!(counted(&h).is_empty());
}

const WENT_AWAY: &str = "Your BTCUSDT order was changed. Its stop loss at 80 went away after the change. If you didn’t remove it, please add it again.";
const NOT_SET: &str = "Your BTCUSDT order was changed, but Bitget dropped its stop loss at 80, and we couldn’t set it again. Please add it now.";
const ON_POSITION: &str = "Your BTCUSDT order was changed, and 2 BTC of it has filled. Bitget dropped its stop loss at 80 with the change, so we placed it on your position for that size.";
const UNCONFIRMED: &str = "Your BTCUSDT order was changed, but we couldn’t confirm that it still has its stop loss at 80. Check your open orders and position.";

#[test]
fn an_order_cancelled_meanwhile_needs_nothing() {
    let mut h = edited(stops("80", ""));
    listed(&mut h, vec![]);
    detail(&mut h, "canceled", "0", stops("", ""));
    told(&h, None);
}

#[test]
fn a_list_that_is_late_is_read_once_more() {
    let mut h = edited(stops("80", ""));
    listed(&mut h, vec![]);
    detail(&mut h, "live", "0", stops("80", ""));
    listed(&mut h, vec![row("2", stops("80", ""))]);
    told(&h, None);

    let mut h = edited(stops("80", ""));
    for _ in 0..2 {
        listed(&mut h, vec![]);
        detail(&mut h, "live", "0", stops("80", ""));
    }
    told(&h, Some(UNCONFIRMED));
}

#[test]
fn a_read_that_proves_nothing_says_so_and_sends_nothing() {
    for (status, body) in [
        (
            200,
            r#"{"code":"40010","msg":"timeout","data":null}"#.to_owned(),
        ),
        (200, "{}".into()),
        (
            200,
            json!({"code":"00000","data":{"entrustedList":[{"orderId":"2"}]}}).to_string(),
        ),
    ] {
        let mut h = edited(stops("80", ""));
        h.respond(LIST, status, &body);
        told(&h, Some(UNCONFIRMED));
        // The edit holds, and the next order goes out.
        assert_eq!(h.engine.store().order("2").unwrap().price, 95.0);
    }
}

/// A page's write engine gets its rows from a source, never Bitget's messages.
#[test]
fn a_page_does_not_put_back_a_stop_the_trader_removed_either() {
    for removed in [true, false] {
        let mut source = Harness::classic();
        stream(
            &mut source,
            with(
                row("1", stops("80", "")),
                json!({"price":"90","uTime":"100"}),
            ),
        );
        let mut page = Harness::started_configure(
            FixtureOptions {
                key: Some("key".into()),
                secret: Some("secret".into()),
                passphrase: Some("pass".into()),
                ..FixtureOptions::default()
            },
            false,
            |engine| engine.set_frame_fed().unwrap(),
        );
        page.respond("/contracts", 200, CONTRACTS);
        let feed = |source: &mut Harness, page: &mut Harness| {
            source.now += 10.0;
            page.now = source.now;
            let frame = source.engine.snapshot_frame(source.now).to_vec();
            page.engine.apply_frame(page.now, &frame, true).unwrap();
            page.collect();
        };
        feed(&mut source, &mut page);
        page.command(Command::AmendOrder {
            command: 7,
            id: "1".into(),
            price: Some(95.0),
            amount: None,
        });
        let (modify, _) = write(&mut page, "/modify-order");
        accept(&mut page, &modify, "2");
        if removed {
            stream(
                &mut source,
                with(row("2", stops("80", "")), json!({"uTime":"200"})),
            );
            feed(&mut source, &mut page);
        }
        stream(
            &mut source,
            with(row("2", stops("", "")), json!({"uTime":"300"})),
        );
        feed(&mut source, &mut page);
        listed(&mut page, vec![row("2", stops("", ""))]);
        if removed {
            told(&page, Some(WENT_AWAY));
        } else {
            write(&mut page, "/modify-order");
        }
    }
}

#[test]
fn a_read_without_an_answer_after_a_drop_leaves_it_open() {
    let mut h = edited(stops("80", ""));
    listed(&mut h, vec![row("2", stops("", ""))]);
    let (modify, _) = write(&mut h, "/modify-order");
    accept(&mut h, &modify, "2");
    let read = h.take(LIST);
    h.event(safe_cex_engine::Event::HttpFailed {
        request: read.id,
        error: "timeout",
    });
    failed(&h, "we couldn’t confirm that it went back");
}

/// An edit Bitget refused says so, and nothing of stops.
#[test]
fn a_refused_edit_says_that_the_order_was_not_changed() {
    let mut h = Harness::classic();
    stream(
        &mut h,
        with(row("1", stops("80", "120")), json!({"price":"90"})),
    );
    h.requests.clear();
    h.events.clear();
    h.command(Command::AmendOrder {
        command: 7,
        id: "1".into(),
        price: Some(95.0),
        amount: None,
    });
    let (modify, _) = write(&mut h, "/modify-order");
    refuse(&mut h, &modify);
    failed(&h, "Your BTCUSDT order was not changed: ");
    assert!(counted(&h).is_empty());
}

/// The part that filled after the stop was set again has Bitget's own, for that part's size.
#[test]
fn a_position_stop_covers_only_what_has_none_yet() {
    let sized = |size: &str| with(plan("loss_plan", "80"), json!({"size":size}));
    for (rows, size) in [
        (vec![sized("0.3")], Some("0.5")),
        (vec![sized("0.3"), sized("0.1")], Some("0.4")),
        // Another price, or the other kind, covers nothing.
        (
            vec![
                with(sized("0.3"), json!({"triggerPrice":"81"})),
                plan("profit_plan", "80"),
            ],
            Some("0.8"),
        ),
        (vec![sized("0.3"), sized("0.5")], None),
        (
            vec![with(plan("pos_loss", "80"), json!({"size":"0.1"}))],
            None,
        ),
    ] {
        let mut h = edited(stops("80", ""));
        let filled = |size: &str, presets| with(row("2", presets), json!({"baseVolume":size}));
        listed(&mut h, vec![filled("0.5", stops("", ""))]);
        let (modify, _) = write(&mut h, "/modify-order");
        accept(&mut h, &modify, "2");
        listed(&mut h, vec![filled("0.8", stops("80", ""))]);
        plans(&mut h, rows);
        let Some(size) = size else {
            assert!(h.done[0].1.is_ok());
            wrote_nothing_more(&h);
            continue;
        };
        let (place, body) = write(&mut h, "/place-tpsl-order");
        assert_eq!(body["size"], size);
        accept(&mut h, &place, "50");
        let part = if size == "0.8" {
            "that size"
        } else {
            "the part that had none"
        };
        let said = format!(
            "Your BTCUSDT order was changed, and 0.8 BTC of it has filled. Bitget dropped its stop loss at 80 with the change, so we placed it on your position for {part}."
        );
        told(&h, Some(&said));
    }
}

/// More fills while the position's stops are read: both are read at one size, or neither counts.
#[test]
fn a_fill_during_the_read_has_the_stops_read_again() {
    let mut h = edited(stops("80", ""));
    let filled = |size: &str, presets| {
        with(
            row("2", presets),
            json!({"baseVolume":size,"status":"partially_filled"}),
        )
    };
    listed(&mut h, vec![filled("0.5", stops("", ""))]);
    let (modify, _) = write(&mut h, "/modify-order");
    accept(&mut h, &modify, "2");
    listed(&mut h, vec![filled("0.5", stops("80", ""))]);
    stream(&mut h, filled("0.8", stops("80", "")));
    let sized = with(plan("loss_plan", "80"), json!({"size":"0.3"}));
    plans(&mut h, vec![sized.clone()]);
    wrote_nothing_more(&h);
    plans(&mut h, vec![sized]);
    let (_, body) = write(&mut h, "/place-tpsl-order");
    assert_eq!(body["size"], "0.5");
}

/// A list row without the two fields says nothing: no stop is set, and none is asked for.
#[test]
fn a_list_row_that_does_not_name_them_is_not_a_drop() {
    let mut h = edited(stops("80", ""));
    listed(&mut h, vec![row("2", json!({}))]);
    told(&h, Some(UNCONFIRMED));
    assert!(counted(&h).is_empty());

    // Nor does one after the stop was set again say that it is still missing.
    let mut h = edited(stops("80", ""));
    listed(&mut h, vec![row("2", stops("", ""))]);
    let (modify, _) = write(&mut h, "/modify-order");
    accept(&mut h, &modify, "2");
    listed(&mut h, vec![row("2", json!({}))]);
    told(
        &h,
        Some(
            "Your BTCUSDT order was changed, but Bitget dropped its stop loss at 80, and we couldn’t confirm that it went back. Check your open orders and position, and add it if missing.",
        ),
    );
}

/// One was dropped and is set again; the other went away by itself and is not.
#[test]
fn one_dropped_and_one_gone_are_told_apart() {
    let mut h = edited(stops("80", "120"));
    stream(&mut h, row("2", stops("", "120")));
    stream(&mut h, row("2", stops("", "")));
    listed(&mut h, vec![row("2", stops("", ""))]);
    let (modify, body) = write(&mut h, "/modify-order");
    assert_eq!(body["newPresetStopLossPrice"], "80");
    assert!(body.get("newPresetStopSurplusPrice").is_none());
    accept(&mut h, &modify, "2");
    listed(&mut h, vec![row("2", stops("80", ""))]);
    told(
        &h,
        Some(
            "Your BTCUSDT order was changed. Bitget dropped its stop loss at 80 with the change, so we set it again. Its take profit at 120 went away after the change. If you didn’t remove it, please add it again.",
        ),
    );
}

fn filled(size: &str, presets: Value) -> Value {
    with(
        row("2", presets),
        json!({"baseVolume":size,"status":"partially_filled"}),
    )
}

/// The stop was dropped and set again while this much had filled: the position's stops are read.
fn set_again_at(h: &mut Harness, size: &str) {
    listed(h, vec![filled(size, stops("", ""))]);
    let (modify, _) = write(h, "/modify-order");
    accept(h, &modify, "2");
    listed(h, vec![filled(size, stops("80", ""))]);
}

const NOT_CONFIRMED: &str = "Your BTCUSDT order was changed, but Bitget dropped its stop loss at 80, and we couldn’t confirm that it went back. Check your open orders and position, and add it if missing.";

/// A stop from before the edit, or of another entry, covers other fills.
#[test]
fn a_stop_from_before_the_edit_covers_nothing_of_the_new_order() {
    for (earlier, size) in [
        (json!({"size":"0.5","cTime":"999"}), "0.3"),
        (json!({"size":"0.2","cTime":"1000"}), "0.1"),
    ] {
        let mut h = edited(stops("80", ""));
        set_again_at(&mut h, "0.3");
        plans(&mut h, vec![with(plan("loss_plan", "80"), earlier)]);
        let (_, body) = write(&mut h, "/place-tpsl-order");
        assert_eq!(body["size"], size);
    }
    // One for the whole position covers all, whenever it is from.
    let mut h = edited(stops("80", ""));
    set_again_at(&mut h, "0.3");
    plans(
        &mut h,
        vec![with(plan("pos_loss", "80"), json!({"cTime":"999"}))],
    );
    assert!(h.done[0].1.is_ok());
    wrote_nothing_more(&h);
    // Nothing says when this one is from.
    let mut h = edited(stops("80", ""));
    set_again_at(&mut h, "0.3");
    plans(
        &mut h,
        vec![with(plan("loss_plan", "80"), json!({"cTime":""}))],
    );
    told(&h, Some(NOT_CONFIRMED));
}

/// An entry that had partly filled: its new order may count those fills, which have their stop.
#[test]
fn fills_from_before_the_edit_get_no_second_stop() {
    for (first, last, size) in [
        // Seen with less than had filled before, so it counts its own.
        ("0", "0.3", Some("0.3")),
        ("0.5", "0.8", None),
    ] {
        let mut h = Harness::classic();
        stream(
            &mut h,
            with(
                row("1", stops("80", "")),
                json!({"price":"90","baseVolume":"0.5","status":"partially_filled"}),
            ),
        );
        h.requests.clear();
        h.events.clear();
        h.command(Command::AmendOrder {
            command: 7,
            id: "1".into(),
            price: Some(95.0),
            amount: None,
        });
        let (modify, _) = write(&mut h, "/modify-order");
        h.reply(modify.id, 200, TAKEN);
        listed(&mut h, vec![filled(first, stops("", ""))]);
        let (modify, _) = write(&mut h, "/modify-order");
        accept(&mut h, &modify, "2");
        listed(&mut h, vec![filled(last, stops("80", ""))]);
        plans(
            &mut h,
            vec![with(
                plan("loss_plan", "80"),
                json!({"size":"0.5","cTime":"900"}),
            )],
        );
        match size {
            Some(size) => assert_eq!(write(&mut h, "/place-tpsl-order").1["size"], size),
            None => told(&h, Some(NOT_CONFIRMED)),
        }
    }
}

/// A size that never stands still is never used.
#[test]
fn an_order_that_keeps_filling_gets_a_warning_and_no_stop() {
    let mut h = edited(stops("80", ""));
    set_again_at(&mut h, "0.5");
    for size in ["0.6", "0.7", "0.8", "0.9"] {
        stream(&mut h, filled(size, stops("80", "")));
        plans(
            &mut h,
            vec![with(plan("loss_plan", "80"), json!({"size":"0.1"}))],
        );
    }
    told(&h, Some(NOT_CONFIRMED));
}
