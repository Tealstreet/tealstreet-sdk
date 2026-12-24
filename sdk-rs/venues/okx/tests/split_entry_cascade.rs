//! TEAL-185: an entry split into several lots shares one stop-loss and one
//! take-profit, sized to the whole amount. Its legs are cancelled only once
//! every lot is confirmed cancelled with zero fill.
#![allow(dead_code)]
mod support;

use safe_cex_engine::model::*;
use safe_cex_engine::{Action, Command, Engine, Event, Method, Notice, Outcome};
use safe_cex_venue_okx::Okx;
use support::*;

const OWNER: u32 = 185;
/// The 25 characters before a split lot's index and total.
const PRE: &str = "4415b2ef965e42BCcDeFgHiJk";

fn lot_id(index: char, total: char, mark: char) -> String {
    format!("{PRE}{index}{total}LK02{mark}")
}
fn leg_id(total: char, mark: char) -> String {
    format!("{PRE}0{total}LK02{mark}")
}

fn order(id: &str, kind: OrderType, client: Option<String>, filled: f64) -> Order {
    let leg = kind != OrderType::Limit;
    Order {
        id: id.into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind,
        side: if leg { OrderSide::Sell } else { OrderSide::Buy },
        price: 38000.,
        amount: 1.,
        filled,
        remaining: 1. - filled,
        reduce_only: leg,
        close: None,
        client_order_id: client,
        time_in_force: Some(TimeInForce::GoodTillCancel),
        last_update: 4.,
        trigger_type: leg.then_some(StopTriggerType::LastPrice),
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}

/// A three-lot bracket: lots `1`, `2`, `3`, stop algo `4`, take-profit algo `5`.
fn split(mark: char) -> Engine<Okx> {
    let mut e = trading_engine();
    let store = e.store_mut();
    for (id, index) in [("1", '1'), ("2", '2'), ("3", '3')] {
        store.upsert_order(order(
            id,
            OrderType::Limit,
            Some(lot_id(index, '3', mark)),
            0.,
        ));
    }
    store.upsert_order(order(
        "4_sl",
        OrderType::StopLoss,
        Some(leg_id('3', 's')),
        0.,
    ));
    store.upsert_order(order(
        "5_tp",
        OrderType::TakeProfit,
        Some(leg_id('3', 't')),
        0.,
    ));
    e
}

fn cancel(e: &mut Engine<Okx>, ids: &[&str]) -> Vec<Action> {
    e.handle(
        5.,
        Event::Command(Command::CancelOrders {
            command: OWNER,
            ids: ids.iter().map(|id| (*id).to_owned()).collect(),
        }),
    );
    prepared(e, 5.)
}

fn place(e: &mut Engine<Okx>, json: &str) -> Vec<Action> {
    e.handle(
        5.,
        Event::Command(Command::PlaceOrders {
            command: OWNER,
            orders: vec![serde_json::from_str(json).unwrap()],
        }),
    );
    prepared(e, 5.)
}

fn request(out: &[Action]) -> &safe_cex_engine::HttpRequest {
    out.iter()
        .find_map(|a| match a {
            Action::Http(r) if !r.url.contains("orders-pending") || r.method != Method::Get => {
                Some(r)
            }
            _ => None,
        })
        .expect("next call")
}

fn calls(out: &[Action]) -> bool {
    out.iter().any(|a| matches!(a, Action::Http(_)))
}

fn ok_cancel(e: &mut Engine<Okx>, out: &[Action], now: f64) -> Vec<Action> {
    let r = request(out);
    let mut rows: Vec<serde_json::Value> =
        serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
    for row in &mut rows {
        row["sCode"] = "0".into();
        row["sMsg"] = "".into();
    }
    let action = Action::Http(r.clone());
    reply(
        e,
        &action,
        &serde_json::json!({"code":"0","data":rows}).to_string(),
        now,
    );
    prepared(e, now)
}

fn row(ord_id: &str, client: &str, state: &str, filled: &str) -> String {
    format!(
        r#"{{"instId":"BTC-USDT-SWAP","ordId":"{ord_id}","clOrdId":"{client}","state":"{state}","accFillSz":"{filled}","sz":"1","side":"buy","ordType":"limit","cTime":"0"}}"#
    )
}

/// Answers the read-back of a lot this command cancelled, by its `ordId`.
fn entry_read(
    e: &mut Engine<Okx>,
    out: &[Action],
    ord_id: &str,
    index: char,
    state: &str,
    filled: &str,
) -> Vec<Action> {
    let r = request(out);
    assert_eq!(r.method, Method::Get);
    assert!(
        r.url.contains("/api/v5/trade/order?") && r.url.ends_with(&format!("ordId={ord_id}")),
        "{}",
        r.url
    );
    let body = envelope(&row(ord_id, &lot_id(index, '3', 'X'), state, filled));
    let action = Action::Http(r.clone());
    reply(e, &action, &body, 6.);
    prepared(e, 6.)
}

/// Answers the read of a sibling lot this command didn't cancel, by its `clOrdId`.
fn sibling_read(e: &mut Engine<Okx>, out: &[Action], index: char, body: &str) -> Vec<Action> {
    let r = request(out);
    assert_eq!(r.method, Method::Get);
    assert!(
        r.url.contains("/api/v5/trade/order?")
            && r.url
                .ends_with(&format!("clOrdId={}", lot_id(index, '3', 'X'))),
        "{}",
        r.url
    );
    let action = Action::Http(r.clone());
    reply(e, &action, body, 6.);
    prepared(e, 6.)
}

fn sibling(index: char, state: &str, filled: &str) -> String {
    let ord_id = index.to_string();
    envelope(&row(&ord_id, &lot_id(index, '3', 'X'), state, filled))
}

fn leg_read(e: &mut Engine<Okx>, out: &[Action], mark: char, algo: &str) -> Vec<Action> {
    let r = request(out);
    assert_eq!(r.method, Method::Get);
    let expected = leg_id('3', mark);
    assert!(
        r.url.contains("/api/v5/trade/order-algo?")
            && r.url.ends_with(&format!("algoClOrdId={expected}")),
        "{}",
        r.url
    );
    let body = envelope(&format!(
        r#"{{"instId":"BTC-USDT-SWAP","algoId":"{algo}","algoClOrdId":"{expected}","state":"live","ordType":"conditional","side":"sell","reduceOnly":"true"}}"#
    ));
    let action = Action::Http(r.clone());
    reply(e, &action, &body, 7.);
    prepared(e, 7.)
}

fn cancels_algo(out: &[Action], algo: &str) -> bool {
    let r = request(out);
    r.url.ends_with("/cancel-algos")
        && r.body
            .as_deref()
            .unwrap()
            .contains(&format!("\"algoId\":\"{algo}\""))
}

fn done(out: &[Action]) -> bool {
    out.iter().any(|a| {
        matches!(
            a,
            Action::Notice(Notice::CommandDone { command: OWNER, .. })
        )
    })
}

fn failed(out: &[Action]) -> Option<String> {
    out.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed {
            command: OWNER,
            error,
        }) => Some(error.message.clone()),
        _ => None,
    })
}

/// Cancels both legs after their reads, then expects success.
fn cancels_both_legs(e: &mut Engine<Okx>, out: &[Action]) {
    let out = leg_read(e, out, 's', "4");
    assert!(cancels_algo(&out, "4"));
    let out = ok_cancel(e, &out, 7.);
    let out = leg_read(e, &out, 't', "5");
    assert!(cancels_algo(&out, "5"));
    let out = ok_cancel(e, &out, 8.);
    assert!(done(&out), "{out:?}");
}

#[test]
fn every_lot_of_a_split_bracket_and_its_legs_share_one_link() {
    let mut e = trading_engine();
    let out = place(
        &mut e,
        r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":2500,"price":38000,"stopLoss":36000,"takeProfit":42000}"#,
    );
    let lots: Vec<serde_json::Value> =
        serde_json::from_str(request(&out).body.as_deref().unwrap()).unwrap();
    assert_eq!(lots.len(), 3);
    let ids: Vec<String> = lots
        .iter()
        .map(|lot| lot["clOrdId"].as_str().unwrap().to_owned())
        .collect();
    for (index, id) in ids.iter().enumerate() {
        assert_eq!(id.len(), 32, "{id}");
        assert_eq!(&id[25..26], (index + 1).to_string(), "lot index: {id}");
        assert_eq!(&id[26..27], "3", "lot total: {id}");
        assert_eq!(&id[27..29], "LK", "{id}");
        assert!(id.ends_with('X'), "a split lot naming both legs: {id}");
        assert_eq!(id[..25], ids[0][..25]);
        assert_eq!(
            id[27..31],
            ids[0][27..31],
            "every lot carries one write count"
        );
    }
    assert_ne!(&ids[0][29..31], "00", "sealed");
    let stem = format!("{}0{}", &ids[0][..25], &ids[0][26..31]);
    let action = Action::Http(request(&out).clone());
    reply(
        &mut e,
        &action,
        &envelope(
            r#"{"ordId":"1","sCode":"0","sMsg":""},{"ordId":"2","sCode":"0","sMsg":""},{"ordId":"3","sCode":"0","sMsg":""}"#,
        ),
        6.,
    );
    let out = prepared(&mut e, 6.);
    let stop: serde_json::Value =
        serde_json::from_str(request(&out).body.as_deref().unwrap()).unwrap();
    assert_eq!(stop["algoClOrdId"], format!("{stem}s"));
    assert_eq!(stop["sz"], "2500", "one leg covers the whole bracket");
    let action = Action::Http(request(&out).clone());
    reply(
        &mut e,
        &action,
        &envelope(r#"{"algoId":"4","sCode":"0","sMsg":""}"#),
        7.,
    );
    let out = prepared(&mut e, 7.);
    let take: serde_json::Value =
        serde_json::from_str(request(&out).body.as_deref().unwrap()).unwrap();
    assert_eq!(take["algoClOrdId"], format!("{stem}t"));
}

#[test]
fn a_stop_only_split_lot_names_only_its_stop() {
    let mut e = trading_engine();
    let out = place(
        &mut e,
        r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1500,"price":38000,"stopLoss":36000}"#,
    );
    let lots: Vec<serde_json::Value> =
        serde_json::from_str(request(&out).body.as_deref().unwrap()).unwrap();
    assert_eq!(lots.len(), 2);
    for lot in &lots {
        assert!(lot["clOrdId"].as_str().unwrap().ends_with('Y'), "{lot}");
    }
}

#[test]
fn cancelling_every_lot_unfilled_cancels_the_legs() {
    let mut e = split('X');
    let out = cancel(&mut e, &["1", "2", "3"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let out = entry_read(&mut e, &out, "1", '1', "canceled", "0");
    let out = entry_read(&mut e, &out, "2", '2', "canceled", "0");
    let out = entry_read(&mut e, &out, "3", '3', "canceled", "0");
    cancels_both_legs(&mut e, &out);
}

#[test]
fn the_last_lot_cancelled_reads_its_siblings_and_cancels_the_legs() {
    let mut e = split('X');
    let out = cancel(&mut e, &["3"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let out = entry_read(&mut e, &out, "3", '3', "canceled", "0");
    let out = sibling_read(&mut e, &out, '1', &sibling('1', "canceled", "0"));
    let out = sibling_read(&mut e, &out, '2', &sibling('2', "mmp_canceled", "0"));
    cancels_both_legs(&mut e, &out);
}

#[test]
fn a_live_sibling_keeps_the_legs_without_a_warning() {
    let mut e = split('X');
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let out = entry_read(&mut e, &out, "1", '1', "canceled", "0");
    let out = sibling_read(&mut e, &out, '2', &sibling('2', "live", "0"));
    assert!(!calls(&out), "the third lot and the legs are never read");
    assert!(done(&out), "{out:?}");
}

#[test]
fn a_filled_sibling_keeps_the_legs() {
    for (state, filled) in [
        ("canceled", "200"),
        ("partially_filled", "1"),
        ("filled", "1000"),
    ] {
        let mut e = split('X');
        let out = cancel(&mut e, &["1"]);
        let out = ok_cancel(&mut e, &out, 6.);
        let out = entry_read(&mut e, &out, "1", '1', "canceled", "0");
        let out = sibling_read(&mut e, &out, '2', &sibling('2', state, filled));
        assert!(!calls(&out), "{state}: legs never read");
        assert!(done(&out), "{state}: {out:?}");
    }
}

#[test]
fn a_partly_filled_cancelled_lot_keeps_the_legs() {
    let mut e = split('X');
    let out = cancel(&mut e, &["2"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let out = entry_read(&mut e, &out, "2", '2', "canceled", "10");
    assert!(!calls(&out), "no sibling or leg is read");
    assert!(done(&out), "{out:?}");
}

#[test]
fn a_lot_filled_in_the_store_keeps_the_legs_when_the_rest_are_cancelled() {
    let mut e = split('X');
    e.store_mut().upsert_order(order(
        "1",
        OrderType::Limit,
        Some(lot_id('1', '3', 'X')),
        0.5,
    ));
    let out = cancel(&mut e, &["2", "3"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let out = entry_read(&mut e, &out, "2", '2', "canceled", "0");
    // The filled lot is read back from OKX, and its fill ends the cascade.
    let out = sibling_read(&mut e, &out, '1', &sibling('1', "partially_filled", "0.5"));
    let out = entry_read(&mut e, &out, "3", '3', "canceled", "0");
    assert!(!calls(&out), "legs are never read");
    assert!(done(&out), "{out:?}");
}

#[test]
fn a_sibling_okx_has_no_record_of_is_named() {
    let mut e = split('X');
    let out = cancel(&mut e, &["3"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let out = entry_read(&mut e, &out, "3", '3', "canceled", "0");
    let out = sibling_read(
        &mut e,
        &out,
        '1',
        r#"{"code":"51603","msg":"Order does not exist","data":[]}"#,
    );
    assert!(!calls(&out), "legs are never read on a guess");
    let message = failed(&out).expect("a visible warning");
    assert!(
        message.contains("part 1 of 3") && message.contains("may still be open"),
        "{message}"
    );
    // The sibling is named by its native id when the store knows it.
    assert!(message.contains("order 1"), "{message}");
}

#[test]
fn a_failed_or_foreign_sibling_read_is_named() {
    let foreign = envelope(&row("9", &lot_id('1', '3', 'B'), "canceled", "0"));
    for body in [
        r#"{"code":"50001","msg":"Service temporarily unavailable","data":[]}"#.to_owned(),
        foreign,
        sibling('1', "", "0"),
        sibling('1', "canceled", "-1"),
    ] {
        let mut e = split('X');
        let out = cancel(&mut e, &["3"]);
        let out = ok_cancel(&mut e, &out, 6.);
        let out = entry_read(&mut e, &out, "3", '3', "canceled", "0");
        let out = sibling_read(&mut e, &out, '1', &body);
        assert!(!calls(&out), "{body}");
        let message = failed(&out).unwrap_or_else(|| panic!("{body}: {out:?}"));
        assert!(
            message.contains("part 1 of 3") && message.contains("may still be open"),
            "{body}: {message}"
        );
    }
}

#[test]
fn an_unconfirmed_cancelled_lot_stops_the_cascade_for_its_siblings() {
    let mut e = split('X');
    let out = cancel(&mut e, &["1", "2", "3"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let out = entry_read(&mut e, &out, "1", '1', "canceled", "0");
    let out = entry_read(&mut e, &out, "2", '2', "live", "0");
    let out = entry_read(&mut e, &out, "3", '3', "canceled", "0");
    assert!(!calls(&out), "legs are never read");
    let message = failed(&out).expect("a visible warning");
    assert!(
        message.contains("entry 2") && message.contains("may still be open"),
        "{message}"
    );
}

#[test]
fn split_lots_the_store_has_not_seen_are_found_from_okx() {
    let mut e = trading_engine();
    let out = place(
        &mut e,
        r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":2500,"price":38000,"stopLoss":36000,"takeProfit":42000}"#,
    );
    let lots: Vec<serde_json::Value> =
        serde_json::from_str(request(&out).body.as_deref().unwrap()).unwrap();
    let ids: Vec<String> = lots
        .iter()
        .map(|lot| lot["clOrdId"].as_str().unwrap().to_owned())
        .collect();
    let stem = format!("{}0{}", &ids[0][..25], &ids[0][26..31]);
    let action = Action::Http(request(&out).clone());
    reply(
        &mut e,
        &action,
        &envelope(
            r#"{"ordId":"11","sCode":"0","sMsg":""},{"ordId":"12","sCode":"0","sMsg":""},{"ordId":"13","sCode":"0","sMsg":""}"#,
        ),
        6.,
    );
    let mut out = prepared(&mut e, 6.);
    for (algo, at) in [("14", 7.), ("15", 8.)] {
        let action = Action::Http(request(&out).clone());
        reply(
            &mut e,
            &action,
            &envelope(&format!(r#"{{"algoId":"{algo}","sCode":"0","sMsg":""}}"#)),
            at,
        );
        out = prepared(&mut e, at);
    }
    let out = cancel(&mut e, &["13"]);
    let out = ok_cancel(&mut e, &out, 9.);
    let r = request(&out).clone();
    assert!(r.url.ends_with("ordId=13"), "{}", r.url);
    reply(
        &mut e,
        &Action::Http(r),
        &envelope(&row("13", &ids[2], "canceled", "0")),
        9.,
    );
    let mut out = prepared(&mut e, 9.);
    for (ord_id, id) in [("11", &ids[0]), ("12", &ids[1])] {
        let r = request(&out).clone();
        assert!(r.url.ends_with(&format!("clOrdId={id}")), "{}", r.url);
        reply(
            &mut e,
            &Action::Http(r),
            &envelope(&row(ord_id, id, "canceled", "0")),
            9.,
        );
        out = prepared(&mut e, 9.);
    }
    let r = request(&out).clone();
    assert!(
        r.url.ends_with(&format!("algoClOrdId={stem}s")),
        "{}",
        r.url
    );
}

#[test]
fn a_bracket_above_the_lot_cap_places_unlinked_and_its_cancel_warns() {
    let mut e = trading_engine();
    let out = place(
        &mut e,
        r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":20500,"price":38000,"stopLoss":36000,"takeProfit":42000}"#,
    );
    let first: Vec<serde_json::Value> =
        serde_json::from_str(request(&out).body.as_deref().unwrap()).unwrap();
    assert_eq!(first.len(), 20, "the first batch of 21 lots");
    for lot in &first {
        let id = lot["clOrdId"].as_str().unwrap();
        assert_eq!(id.len(), 32, "{id}");
        assert_eq!(&id[27..31], "LK00", "the unlinked-lot marker: {id}");
        assert!(id.ends_with('U'), "{id}");
    }
    // The marker on a lot names nothing to cancel: the legs stay, with a warning.
    let marker = first[0]["clOrdId"].as_str().unwrap().to_owned();
    let mut e = trading_engine();
    e.store_mut()
        .upsert_order(order("1", OrderType::Limit, Some(marker), 0.));
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    assert!(!calls(&out), "nothing is read or cancelled for its legs");
    let message = failed(&out).expect("a visible warning");
    assert!(
        message.contains("Entry 1")
            && message.contains("stop-loss")
            && message.contains("may still be open"),
        "{message}"
    );
}

#[test]
fn a_filled_lot_above_the_cap_keeps_its_legs_without_a_warning() {
    let mut e = trading_engine();
    let marker = format!("{PRE}00LK00U");
    e.store_mut()
        .upsert_order(order("1", OrderType::Limit, Some(marker), 0.5));
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    assert!(done(&out), "{out:?}");
}

#[test]
fn a_twenty_lot_bracket_is_still_linked() {
    let mut e = trading_engine();
    let out = place(
        &mut e,
        r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":20000,"price":38000,"stopLoss":36000}"#,
    );
    let lots: Vec<serde_json::Value> =
        serde_json::from_str(request(&out).body.as_deref().unwrap()).unwrap();
    assert_eq!(lots.len(), 20);
    let last = lots[19]["clOrdId"].as_str().unwrap();
    assert_eq!(&last[25..27], "KK", "index 20 of 20 in base 62: {last}");
    assert!(last.ends_with('Y'), "{last}");
}

#[test]
fn a_caller_id_shaped_as_a_split_lot_is_refused() {
    let mut e = trading_engine();
    let out = place(
        &mut e,
        &format!(
            r#"{{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":38000,"clientOrderId":"{}"}}"#,
            lot_id('1', '3', 'X')
        ),
    );
    assert!(!calls(&out));
    assert!(failed(&out).is_some_and(|m| m.contains("client order ID")));
}

/// A lot this command cancels whose row has no usable link (none, or a stale client ID)
/// is read as a sibling; a `live` reply there is its cancel still landing, not a live
/// lot, so the legs are named instead of kept silently (reviews of #4007).
fn a_cancelled_lot_read_live_as_a_sibling(client: Option<String>) {
    let mut e = split('X');
    e.store_mut()
        .upsert_order(order("3", OrderType::Limit, client, 0.));
    let out = cancel(&mut e, &["1", "2", "3"]);
    let mut out = ok_cancel(&mut e, &out, 6.);
    let mut sibling_seen = false;
    for _ in 0..8 {
        if !calls(&out) {
            break;
        }
        let url = request(&out).url.clone();
        out = if url.contains("clOrdId=") {
            sibling_seen = true;
            sibling_read(&mut e, &out, '3', &sibling('3', "live", "0"))
        } else {
            let ord_id = url.rsplit("ordId=").next().unwrap().to_owned();
            let index = ord_id.chars().next().unwrap();
            entry_read(&mut e, &out, &ord_id, index, "canceled", "0")
        };
    }
    assert!(sibling_seen, "lot 3 is read as a sibling by its client ID");
    let message = failed(&out).expect("the legs are named, not kept silently");
    assert!(message.contains("may still be open"), "{message}");
}

#[test]
fn a_cancelled_lot_without_a_client_id_read_live_names_the_legs() {
    a_cancelled_lot_read_live_as_a_sibling(None);
}

#[test]
fn a_cancelled_lot_with_a_stale_client_id_read_live_names_the_legs() {
    a_cancelled_lot_read_live_as_a_sibling(Some("stale-client-id".into()));
}

/// A lost sibling read writes nothing: the entry cancel already settled, so the
/// terminal names the failed read, not an unknown write outcome (TEAL-199).
#[test]
fn a_lost_sibling_read_is_a_failed_read_not_an_unknown_write() {
    let mut e = split('X');
    let out = cancel(&mut e, &["3"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let out = entry_read(&mut e, &out, "3", '3', "canceled", "0");
    let read = request(&out).clone();
    assert!(read.url.contains("clOrdId="), "{}", read.url);
    e.handle(
        6.,
        Event::HttpFailed {
            request: read.id,
            error: "timed out",
        },
    );
    let out = prepared(&mut e, 6.);
    assert!(!calls(&out), "no leg is read or cancelled");
    let error = out
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed {
                command: OWNER,
                error,
            }) => Some(error.clone()),
            _ => None,
        })
        .expect("a visible failure");
    assert_ne!(error.outcome, Some(Outcome::Unknown), "{error:?}");
    assert!(
        error.message.contains("follow-up check")
            && error.message.contains("part 1 of 3")
            && error.message.contains("may still be open"),
        "{}",
        error.message
    );
}

/// Cancelling many unlinked lots keeps the terminal within the text budget and
/// still counts every one (TEAL-199).
#[test]
fn many_unlinked_lots_stay_within_the_text_budget() {
    let mut e = trading_engine();
    let ids: Vec<String> = (1..=200)
        .map(|n| format!("{}", 3_000_000_000_000_000_000u64 + n))
        .collect();
    for id in &ids {
        e.store_mut().upsert_order(order(
            id,
            OrderType::Limit,
            Some(format!("{PRE}00LK00U")),
            0.,
        ));
    }
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let mut out = cancel(&mut e, &refs);
    for round in 0..20 {
        if !calls(&out) {
            break;
        }
        out = ok_cancel(&mut e, &out, 6. + f64::from(round));
    }
    let message = failed(&out).expect("a visible warning");
    assert!(message.len() <= 4_000, "{} bytes: {message}", message.len());
    let (_, entries) = message.split_once("of entries ").expect("compact form");
    let (listed, more) = entries.split_once(" and ").expect("a count of the rest");
    let listed: Vec<&str> = listed.split(", ").collect();
    assert!(
        listed.iter().all(|id| ids.iter().any(|i| i == id)),
        "{message}"
    );
    let more: usize = more.strip_suffix(" more").unwrap().parse().unwrap();
    assert_eq!(listed.len() + more, 200, "{message}");
}
