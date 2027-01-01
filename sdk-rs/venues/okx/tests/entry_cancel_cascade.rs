//! TEAL-19 (c): OKX places attached TP/SL as standalone algos, so cancelling an
//! unfilled entry also cancels its legs. A partly filled entry keeps them.
#![allow(dead_code)]
mod support;

use safe_cex_engine::model::*;
use safe_cex_engine::{Action, Command, Engine, Event, Method, Notice, Outcome};
use safe_cex_venue_okx::Okx;
use support::*;

const OWNER: u32 = 19;
const LINK: &str = "4415b2ef965e42BCcDeFgHiJkLmLK02";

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

/// A linked bracket: entry `1`, stop algo `2`, take-profit algo `3`.
fn bracket(filled: f64) -> Engine<Okx> {
    let mut e = trading_engine();
    let store = e.store_mut();
    store.upsert_order(order(
        "1",
        OrderType::Limit,
        Some(format!("{LINK}B")),
        filled,
    ));
    store.upsert_order(order(
        "2_sl",
        OrderType::StopLoss,
        Some(format!("{LINK}s")),
        0.,
    ));
    store.upsert_order(order(
        "3_tp",
        OrderType::TakeProfit,
        Some(format!("{LINK}t")),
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

fn entry_state(e: &mut Engine<Okx>, out: &[Action], state: &str, filled: &str) -> Vec<Action> {
    let r = request(out);
    assert_eq!(
        r.method,
        Method::Get,
        "the fill is read after the entry cancel"
    );
    assert!(
        r.url.contains("/api/v5/trade/order?") && r.url.contains("ordId=1"),
        "{}",
        r.url
    );
    let row = format!(
        r#"{{"instId":"BTC-USDT-SWAP","ordId":"1","clOrdId":"{LINK}B","state":"{state}","accFillSz":"{filled}","sz":"1","side":"buy","ordType":"limit"}}"#
    );
    let action = Action::Http(r.clone());
    reply(e, &action, &envelope(&row), 6.);
    prepared(e, 6.)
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

#[test]
fn a_bracket_entry_and_its_legs_share_one_link() {
    let mut e = trading_engine();
    e.handle(
        5.,
        Event::Command(Command::PlaceOrders {
            command: OWNER,
            orders: vec![
                serde_json::from_str(
                    r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":38000,"stopLoss":36000,"takeProfit":42000}"#,
                )
                .unwrap(),
            ],
        }),
    );
    let out = prepared(&mut e, 5.);
    let entry: Vec<serde_json::Value> =
        serde_json::from_str(request(&out).body.as_deref().unwrap()).unwrap();
    let entry_id = entry[0]["clOrdId"].as_str().unwrap().to_owned();
    assert_eq!(entry_id.len(), 32);
    let link = entry_id.strip_suffix('B').expect("entry names both legs");
    assert_eq!(&link[27..29], "LK", "{link}");
    let action = Action::Http(request(&out).clone());
    reply(
        &mut e,
        &action,
        &envelope(r#"{"ordId":"1","sCode":"0","sMsg":""}"#),
        6.,
    );
    let out = prepared(&mut e, 6.);
    let stop: serde_json::Value =
        serde_json::from_str(request(&out).body.as_deref().unwrap()).unwrap();
    assert_eq!(stop["algoClOrdId"], format!("{link}s"));
    let action = Action::Http(request(&out).clone());
    reply(
        &mut e,
        &action,
        &envelope(r#"{"algoId":"2","sCode":"0","sMsg":""}"#),
        7.,
    );
    let out = prepared(&mut e, 7.);
    let take: serde_json::Value =
        serde_json::from_str(request(&out).body.as_deref().unwrap()).unwrap();
    assert_eq!(take["algoClOrdId"], format!("{link}t"));
}

/// Answers one linked leg read: `None` is OKX's "Order does not exist".
fn leg_read(
    e: &mut Engine<Okx>,
    out: &[Action],
    mark: char,
    live: Option<&str>,
    now: f64,
) -> Vec<Action> {
    let r = request(out);
    assert_eq!(r.method, Method::Get);
    assert!(
        r.url.contains("/api/v5/trade/order-algo?")
            && r.url.ends_with(&format!("algoClOrdId={LINK}{mark}")),
        "{}",
        r.url
    );
    let body = match live {
        Some(algo) => envelope(&format!(
            r#"{{"instId":"BTC-USDT-SWAP","algoId":"{algo}","algoClOrdId":"{LINK}{mark}","state":"live","ordType":"conditional","side":"sell","reduceOnly":"true"}}"#
        )),
        None => r#"{"code":"51603","msg":"Order does not exist","data":[]}"#.into(),
    };
    let action = Action::Http(r.clone());
    reply(e, &action, &body, now);
    prepared(e, now)
}

fn cancels_algo(out: &[Action], algo: &str) -> bool {
    let r = request(out);
    r.url.ends_with("/cancel-algos")
        && r.body
            .as_deref()
            .unwrap()
            .contains(&format!("\"algoId\":\"{algo}\""))
}

#[test]
fn cancelling_an_unfilled_entry_cancels_its_legs() {
    let mut e = bracket(0.);
    let out = cancel(&mut e, &["1"]);
    assert!(request(&out).url.ends_with("/cancel-batch-orders"));
    let out = ok_cancel(&mut e, &out, 6.);
    let out = entry_state(&mut e, &out, "canceled", "0");
    let out = leg_read(&mut e, &out, 's', Some("2"), 6.);
    assert!(cancels_algo(&out, "2"));
    let out = ok_cancel(&mut e, &out, 7.);
    let out = leg_read(&mut e, &out, 't', Some("3"), 7.);
    assert!(cancels_algo(&out, "3"));
    let out = ok_cancel(&mut e, &out, 8.);
    assert!(done(&out), "{out:?}");
}

#[test]
fn legs_and_entry_the_store_has_not_seen_are_found_from_okx() {
    // Only the placement acknowledgement is known: no entry or leg rows yet.
    let mut e = trading_engine();
    e.handle(
        5.,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: vec![
                serde_json::from_str(
                    r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":38000,"stopLoss":30000,"takeProfit":45000}"#,
                )
                .unwrap(),
            ],
        }),
    );
    let out = prepared(&mut e, 5.);
    let placed = request(&out).clone();
    // Follow the bracket this test placed, not the fixed `LINK` fixture.
    let body: serde_json::Value = serde_json::from_str(placed.body.as_deref().unwrap()).unwrap();
    let entry = body[0]["clOrdId"].as_str().unwrap().to_owned();
    let stem = &entry[..31];
    reply(
        &mut e,
        &Action::Http(placed),
        &envelope(r#"{"ordId":"1","sCode":"0","sMsg":""}"#),
        5.5,
    );
    prepared(&mut e, 5.5);
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let r = request(&out).clone();
    assert!(r.url.contains("ordId=1"), "{}", r.url);
    let row = format!(
        r#"{{"instId":"BTC-USDT-SWAP","ordId":"1","clOrdId":"{entry}","state":"canceled","accFillSz":"0","sz":"1","side":"buy","ordType":"limit"}}"#
    );
    reply(&mut e, &Action::Http(r), &envelope(&row), 6.);
    let mut out = prepared(&mut e, 6.);
    for (mark, algo, now) in [('s', "2", 6.), ('t', "3", 7.)] {
        let r = request(&out).clone();
        assert!(
            r.url.ends_with(&format!("algoClOrdId={stem}{mark}")),
            "{}",
            r.url
        );
        let leg = format!(
            r#"{{"instId":"BTC-USDT-SWAP","algoId":"{algo}","algoClOrdId":"{stem}{mark}","state":"live","ordType":"conditional","side":"sell","reduceOnly":"true"}}"#
        );
        reply(&mut e, &Action::Http(r), &envelope(&leg), now);
        let next = prepared(&mut e, now);
        assert!(cancels_algo(&next, algo));
        out = ok_cancel(&mut e, &next, now + 1.);
    }
    assert!(done(&out), "{out:?}");
}

/// Codex FINDINGS at d5b85414 (ruling 6): a read-back whose valid link differs
/// from the one placed, in leg mark or stem, names the legs and reads none.
#[test]
fn a_read_back_link_other_than_the_placed_one_fails_closed() {
    for other in [
        format!("{LINK}S"),
        format!("{}B", LINK.replacen('4', "5", 1)),
    ] {
        let mut e = bracket(0.);
        let out = cancel(&mut e, &["1"]);
        let out = ok_cancel(&mut e, &out, 6.);
        let r = request(&out).clone();
        let row = format!(
            r#"{{"instId":"BTC-USDT-SWAP","ordId":"1","clOrdId":"{other}","state":"canceled","accFillSz":"0","sz":"1","side":"buy","ordType":"limit"}}"#
        );
        reply(&mut e, &Action::Http(r), &envelope(&row), 6.);
        let out = prepared(&mut e, 6.);
        let message = failed(&out).unwrap_or_else(|| panic!("{other}: {out:?}"));
        assert!(
            message.contains("entry 1") && message.contains("may still be open"),
            "{other}: {message}"
        );
    }
}

#[test]
fn a_lost_leg_cancel_names_that_leg_and_the_unchecked_one() {
    let mut e = bracket(0.);
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let out = entry_state(&mut e, &out, "canceled", "0");
    let out = leg_read(&mut e, &out, 's', Some("2"), 6.);
    let write = request(&out).clone();
    e.handle(
        7.,
        Event::HttpFailed {
            request: write.id,
            error: "connection reset",
        },
    );
    let out = prepared(&mut e, 7.);
    assert!(failed(&out).is_none(), "cleanup continues: {out:?}");
    e.prepare_dispatch(120_007.);
    let out = prepared(&mut e, 120_007.);
    let message = failed(&out).expect("a visible failure");
    assert!(
        message.contains("stop-loss of cancelled entry 1")
            && message.contains("take-profit of cancelled entry 1"),
        "{message}"
    );
    assert_ne!(
        e.store().order("1").map(|o| o.status),
        Some(OrderStatus::Open),
        "OKX proved the entry cancelled"
    );
}

#[test]
fn a_plain_generated_id_never_reads_as_a_link() {
    for n in 0..200 {
        let mut e = trading_engine();
        e.handle(
            5.,
            Event::Command(Command::PlaceOrders {
                command: OWNER,
                orders: vec![serde_json::from_str(&format!(
                    r#"{{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":{}}}"#,
                    38000 + n
                ))
                .unwrap()],
            }),
        );
        let out = prepared(&mut e, 5.);
        let rows: Vec<serde_json::Value> =
            serde_json::from_str(request(&out).body.as_deref().unwrap()).unwrap();
        let id = rows[0]["clOrdId"].as_str().unwrap();
        assert!(id.len() < 32 || &id[27..29] != "LK", "{id}");
    }
}

#[test]
fn a_fill_the_store_has_not_seen_keeps_the_legs() {
    let mut e = bracket(0.);
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let out = entry_state(&mut e, &out, "canceled", "0.4");
    assert!(
        !out.iter().any(|a| matches!(a, Action::Http(_))),
        "a partly filled entry keeps its legs"
    );
    assert!(done(&out), "{out:?}");
}

#[test]
fn a_known_partial_fill_never_reads_or_cancels_the_legs() {
    let mut e = bracket(0.4);
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    assert!(done(&out), "{out:?}");
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))));
}

#[test]
fn a_leg_that_stays_open_is_named() {
    let mut e = bracket(0.);
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let out = entry_state(&mut e, &out, "canceled", "0");
    let out = leg_read(&mut e, &out, 's', None, 6.);
    let out = leg_read(&mut e, &out, 't', Some("3"), 6.);
    let r = request(&out).clone();
    let body =
        r#"{"code":"1","msg":"","data":[{"algoId":"3","sCode":"51000","sMsg":"Parameter error"}]}"#;
    reply(&mut e, &Action::Http(r), body, 7.);
    let out = prepared(&mut e, 7.);
    let message = failed(&out).expect("a visible failure");
    assert!(message.contains("take-profit leg 3_tp"), "{message}");
}

#[test]
fn legs_cancelled_in_the_same_command_are_not_cancelled_twice() {
    let mut e = bracket(0.);
    let out = cancel(&mut e, &["1", "2_sl", "3_tp"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let out = ok_cancel(&mut e, &out, 7.);
    // Legs this command already cancels are not even read.
    let out = entry_state(&mut e, &out, "canceled", "0");
    assert!(done(&out), "{out:?}");
}

#[test]
fn an_unlinked_entry_cancel_is_unchanged() {
    let mut e = trading_engine();
    e.store_mut().upsert_order(order(
        "1",
        OrderType::Limit,
        Some("4415b2ef965e42BCrandomrandom1234".into()),
        0.,
    ));
    e.store_mut().upsert_order(order(
        "2_sl",
        OrderType::StopLoss,
        Some("4415b2ef965e42BCrandomrandom123s".into()),
        0.,
    ));
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    assert!(done(&out), "{out:?}");
}

#[test]
fn a_live_entry_after_its_cancel_names_the_legs_it_keeps() {
    let mut e = bracket(0.);
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let out = entry_state(&mut e, &out, "live", "0");
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))));
    let message = failed(&out).expect("a visible failure");
    assert!(
        message.contains("entry 1") && message.contains("stop-loss or take-profit"),
        "{message}"
    );
}

#[test]
fn a_lost_fill_read_names_the_legs_it_keeps() {
    let mut e = bracket(0.);
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let read = request(&out).clone();
    assert_eq!(read.method, Method::Get);
    e.handle(
        6.,
        Event::HttpFailed {
            request: read.id,
            error: "connection reset",
        },
    );
    let out = prepared(&mut e, 6.);
    assert!(
        !out.iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/cancel-algos")))
    );
    let message = failed(&out).expect("a visible failure");
    assert!(
        message.contains("entry 1") && message.contains("stop-loss or take-profit"),
        "{message}"
    );
}

#[test]
fn an_expected_leg_okx_has_not_seen_yet_is_named() {
    let mut e = bracket(0.);
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let out = entry_state(&mut e, &out, "canceled", "0");
    let out = leg_read(&mut e, &out, 's', Some("2"), 6.);
    let out = ok_cancel(&mut e, &out, 7.);
    let out = leg_read(&mut e, &out, 't', None, 7.);
    let message = failed(&out).expect("a possibly in-flight leg is named");
    assert!(
        message.contains("take-profit of cancelled entry 1"),
        "{message}"
    );
    assert!(!message.contains("stop-loss"), "{message}");
}

#[test]
fn a_leg_row_that_isnt_the_entrys_protection_is_never_cancelled() {
    for row in [
        // Same side as the entry, so it cannot protect it.
        r#"{"instId":"BTC-USDT-SWAP","algoId":"2","algoClOrdId":"LINKs","state":"live","side":"buy","reduceOnly":"true"}"#,
        // Not reduce-only.
        r#"{"instId":"BTC-USDT-SWAP","algoId":"2","algoClOrdId":"LINKs","state":"live","side":"sell","reduceOnly":"false"}"#,
        // A different client ID than the link names.
        r#"{"instId":"BTC-USDT-SWAP","algoId":"2","algoClOrdId":"other","state":"live","side":"sell","reduceOnly":"true"}"#,
    ] {
        let mut e = bracket(0.);
        let out = cancel(&mut e, &["1"]);
        let out = ok_cancel(&mut e, &out, 6.);
        let out = entry_state(&mut e, &out, "canceled", "0");
        let r = request(&out).clone();
        reply(
            &mut e,
            &Action::Http(r),
            &envelope(&row.replace("LINK", LINK)),
            6.,
        );
        let out = prepared(&mut e, 6.);
        assert!(!cancels_algo(&out, "2"), "{row}");
        let out = leg_read(&mut e, &out, 't', Some("3"), 6.);
        let out = ok_cancel(&mut e, &out, 7.);
        let message = failed(&out).expect("the unverified leg is named");
        assert!(
            message.contains("stop-loss of cancelled entry 1"),
            "{message}"
        );
    }
}

#[test]
fn an_earlier_unresolved_leg_survives_a_later_lost_cancel() {
    let mut e = bracket(0.);
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let out = entry_state(&mut e, &out, "canceled", "0");
    let r = request(&out).clone();
    reply(
        &mut e,
        &Action::Http(r),
        r#"{"code":"50001","msg":"Service temporarily unavailable","data":[]}"#,
        6.,
    );
    let out = prepared(&mut e, 6.);
    let out = leg_read(&mut e, &out, 't', Some("3"), 6.);
    let write = request(&out).clone();
    e.handle(
        7.,
        Event::HttpFailed {
            request: write.id,
            error: "connection reset",
        },
    );
    let out = prepared(&mut e, 7.);
    let message = failed(&out).expect("a visible failure");
    assert!(
        message.contains("stop-loss of cancelled entry 1")
            && message.contains("take-profit of cancelled entry 1"),
        "{message}"
    );
}

#[test]
fn a_caller_id_shaped_as_a_link_is_refused() {
    let mut e = trading_engine();
    e.handle(
        5.,
        Event::Command(Command::PlaceOrders {
            command: OWNER,
            orders: vec![serde_json::from_str(&format!(
                r#"{{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":38000,"clientOrderId":"{LINK}B"}}"#
            ))
            .unwrap()],
        }),
    );
    let out = prepared(&mut e, 5.);
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(failed(&out).is_some());
}

#[test]
fn a_named_leg_never_placed_on_an_old_entry_is_absent_not_unknown() {
    let mut e = bracket(0.);
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    // The entry was created long before this cancel (engine time is in ms).
    let r = request(&out).clone();
    let row = format!(
        r#"{{"instId":"BTC-USDT-SWAP","ordId":"1","clOrdId":"{LINK}B","state":"canceled","accFillSz":"0","side":"buy","cTime":"-200000"}}"#
    );
    reply(&mut e, &Action::Http(r), &envelope(&row), 6.);
    let out = prepared(&mut e, 6.);
    let out = leg_read(&mut e, &out, 's', None, 6.);
    let out = leg_read(&mut e, &out, 't', None, 6.);
    assert!(done(&out), "{out:?}");
}

#[test]
fn each_bracket_in_a_ladder_carries_its_own_write_bound() {
    let mut e = trading_engine();
    e.handle(
        5.,
        Event::Command(Command::PlaceOrders {
            command: OWNER,
            orders: ["38000", "37000"]
                .iter()
                .map(|price| {
                    serde_json::from_str(&format!(
                        r#"{{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":{price},"stopLoss":30000,"takeProfit":45000}}"#
                    ))
                    .unwrap()
                })
                .collect(),
        }),
    );
    let mut out = prepared(&mut e, 5.);
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(request(&out).body.as_deref().unwrap()).unwrap();
    let entries: Vec<String> = rows
        .iter()
        .map(|row| row["clOrdId"].as_str().unwrap().to_owned())
        .collect();
    // One entry batch, then SL1, SL2, TP1, TP2: the last legs are writes 3 and 4.
    assert_eq!(&entries[0][27..31], "LK03", "{entries:?}");
    assert_eq!(&entries[1][27..31], "LK04", "{entries:?}");
    let action = Action::Http(request(&out).clone());
    reply(
        &mut e,
        &action,
        &serde_json::json!({"code":"0","data":[{"ordId":"1","sCode":"0"},{"ordId":"2","sCode":"0"}]}).to_string(),
        6.,
    );
    out = prepared(&mut e, 6.);
    let mut legs = Vec::new();
    for algo in 0..4 {
        let r = request(&out).clone();
        let body: serde_json::Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
        legs.push(body["algoClOrdId"].as_str().unwrap().to_owned());
        reply(
            &mut e,
            &Action::Http(r),
            &envelope(&format!(
                r#"{{"algoId":"{}","sCode":"0","sMsg":""}}"#,
                10 + algo
            )),
            7.,
        );
        out = prepared(&mut e, 7.);
    }
    let stems: Vec<_> = entries.iter().map(|id| &id[..31]).collect();
    assert_eq!(legs[0], format!("{}s", stems[0]));
    assert_eq!(legs[1], format!("{}s", stems[1]));
    assert_eq!(legs[2], format!("{}t", stems[0]));
    assert_eq!(legs[3], format!("{}t", stems[1]));
}

#[test]
fn an_unlinked_order_cancelled_before_its_row_is_not_read_back() {
    let mut e = trading_engine();
    e.handle(
        5.,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: vec![
                serde_json::from_str(
                    r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":38000}"#,
                )
                .unwrap(),
            ],
        }),
    );
    let out = prepared(&mut e, 5.);
    let action = Action::Http(request(&out).clone());
    reply(
        &mut e,
        &action,
        &envelope(r#"{"ordId":"1","sCode":"0","sMsg":""}"#),
        5.5,
    );
    prepared(&mut e, 5.5);
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    assert!(done(&out), "{out:?}");
}

#[test]
fn a_long_ladder_links_every_bracket() {
    let mut e = trading_engine();
    e.handle(
        5.,
        Event::Command(Command::PlaceOrders {
            command: OWNER,
            orders: (0..40)
                .map(|n| {
                    serde_json::from_str(&format!(
                        r#"{{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":{},"stopLoss":30000,"takeProfit":45000}}"#,
                        38000 - n
                    ))
                    .unwrap()
                })
                .collect(),
        }),
    );
    let out = prepared(&mut e, 5.);
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(request(&out).body.as_deref().unwrap()).unwrap();
    // 40 entries in two batches; the first batch's last bracket ends on its TP,
    // write 1 + 40 + 20 = 61, and nothing is left unlinked.
    for row in &rows {
        let id = row["clOrdId"].as_str().unwrap();
        assert_eq!(&id[27..29], "LK", "{id}");
    }
    assert_eq!(&rows[19]["clOrdId"].as_str().unwrap()[29..31], "0z");
}

#[test]
fn a_ladder_too_long_to_count_is_refused_before_any_write() {
    let mut e = trading_engine();
    e.handle(
        5.,
        Event::Command(Command::PlaceOrders {
            command: OWNER,
            orders: (0..1922)
                .map(|n| {
                    serde_json::from_str(&format!(
                        r#"{{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":{},"stopLoss":30000,"takeProfit":45000}}"#,
                        38000 - n
                    ))
                    .unwrap()
                })
                .collect(),
        }),
    );
    let out = prepared(&mut e, 5.);
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))));
    let message = failed(&out).expect("refused");
    assert!(message.contains("smaller groups"), "{message}");
}

#[test]
fn any_caller_id_in_the_link_namespace_is_refused_as_invalid() {
    for id in [
        "4415b2ef965e42BCabcdefghijkLK00B",
        "CallerabcdefghijklmnopqrstuLK03x",
    ] {
        let mut e = trading_engine();
        e.handle(
            5.,
            Event::Command(Command::PlaceOrders {
                command: OWNER,
                orders: vec![serde_json::from_str(&format!(
                    r#"{{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":38000,"clientOrderId":"{id}"}}"#
                ))
                .unwrap()],
            }),
        );
        let out = prepared(&mut e, 5.);
        assert!(!out.iter().any(|a| matches!(a, Action::Http(_))), "{id}");
        let message = failed(&out).expect("refused");
        assert!(message.contains("client order ID"), "{id}: {message}");
    }
}

#[test]
fn a_bracket_placed_under_another_broker_code_still_cascades() {
    // A sub-broker client linked it; this client runs the default broker code.
    let link = "9ab882ede824SUDEcDeFgHiJkLmLK02";
    let mut e = trading_engine();
    let store = e.store_mut();
    store.upsert_order(order("1", OrderType::Limit, Some(format!("{link}B")), 0.));
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let r = request(&out).clone();
    assert!(
        r.url.contains("/api/v5/trade/order?"),
        "the entry is read back: {}",
        r.url
    );
    let row = format!(
        r#"{{"instId":"BTC-USDT-SWAP","ordId":"1","clOrdId":"{link}B","state":"canceled","accFillSz":"0","side":"buy"}}"#
    );
    reply(&mut e, &Action::Http(r), &envelope(&row), 6.);
    let out = prepared(&mut e, 6.);
    assert!(
        request(&out).url.ends_with(&format!("algoClOrdId={link}s")),
        "{}",
        request(&out).url
    );
}

#[test]
fn an_engine_sealed_leg_cancel_still_names_every_leg() {
    let mut e = bracket(0.);
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let out = entry_state(&mut e, &out, "canceled", "0");
    let out = leg_read(&mut e, &out, 's', Some("2"), 6.);
    let write = request(&out).clone();
    e.handle(
        7.,
        Event::HttpResponse {
            request: write.id,
            response: safe_cex_engine::Response {
                status: 503,
                headers: "",
                body: "Service Unavailable",
            },
        },
    );
    let out = prepared(&mut e, 7.);
    assert!(failed(&out).is_none(), "cleanup continues: {out:?}");
    e.prepare_dispatch(120_007.);
    let out = prepared(&mut e, 120_007.);
    let message = failed(&out).expect("a visible failure");
    assert!(
        message.contains("stop-loss of cancelled entry 1")
            && message.contains("take-profit of cancelled entry 1"),
        "{message}"
    );
}

#[test]
fn a_large_engine_sealed_cascade_names_its_entries_within_budget() {
    let mut e = trading_engine();
    let ids: Vec<String> = (0..200).map(|n| format!("41488{n:014}")).collect();
    for (n, id) in ids.iter().enumerate() {
        let link = format!("4415b2ef965e42BC{:011}LK02", n);
        e.store_mut()
            .upsert_order(order(id, OrderType::Limit, Some(format!("{link}B")), 0.));
    }
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let mut out = cancel(&mut e, &refs);
    // Entry batches of 20.
    while request(&out).url.ends_with("/cancel-batch-orders") {
        out = ok_cancel(&mut e, &out, 6.);
    }
    // The first entry reads back cancelled and unfilled; its live SL's cancel gets a 503.
    let link = format!("4415b2ef965e42BC{:011}LK02", 0);
    let r = request(&out).clone();
    assert_eq!(r.method, Method::Get);
    let row = format!(
        r#"{{"instId":"BTC-USDT-SWAP","ordId":"{}","clOrdId":"{link}B","state":"canceled","accFillSz":"0","side":"buy"}}"#,
        ids[0]
    );
    reply(&mut e, &Action::Http(r), &envelope(&row), 6.5);
    let out = prepared(&mut e, 6.5);
    let r = request(&out).clone();
    let leg = format!(
        r#"{{"instId":"BTC-USDT-SWAP","algoId":"9","algoClOrdId":"{link}s","state":"live","side":"sell","reduceOnly":"true"}}"#
    );
    reply(&mut e, &Action::Http(r), &envelope(&leg), 6.6);
    let out = prepared(&mut e, 6.6);
    let write = request(&out).clone();
    assert!(write.url.ends_with("/cancel-algos"), "{}", write.url);
    e.handle(
        7.,
        Event::HttpResponse {
            request: write.id,
            response: safe_cex_engine::Response {
                status: 503,
                headers: "",
                body: "Service Unavailable",
            },
        },
    );
    let out = prepared(&mut e, 7.);
    assert!(failed(&out).is_none(), "cleanup continues: {out:?}");
    e.prepare_dispatch(120_007.);
    let out = prepared(&mut e, 120_007.);
    let message = failed(&out).expect("a visible failure");
    assert!(!message.contains("[truncated]"), "{message}");
    assert!(
        message.contains(&ids[0]) && message.contains("more"),
        "{message}"
    );
}

#[test]
fn a_large_refused_cascade_names_its_entries_within_budget() {
    let mut e = trading_engine();
    let ids: Vec<String> = (0..40).map(|n| format!("41488{n:014}")).collect();
    for (n, id) in ids.iter().enumerate() {
        let link = format!("4415b2ef965e42BC{:011}LK02", n);
        e.store_mut()
            .upsert_order(order(id, OrderType::Limit, Some(format!("{link}B")), 0.));
    }
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let mut out = cancel(&mut e, &refs);
    while request(&out).url.ends_with("/cancel-batch-orders") {
        out = ok_cancel(&mut e, &out, 6.);
    }
    // Every entry read-back is refused.
    let mut message = None;
    for _ in 0..ids.len() {
        let r = request(&out).clone();
        reply(
            &mut e,
            &Action::Http(r),
            r#"{"code":"50001","msg":"Service temporarily unavailable","data":[]}"#,
            7.,
        );
        out = prepared(&mut e, 7.);
        if let Some(m) = failed(&out) {
            message = Some(m);
            break;
        }
    }
    let message = message.expect("a visible failure");
    assert!(!message.contains("[truncated]"), "{message}");
    assert!(
        message.contains(&ids[0]) && message.contains(&ids[39]),
        "{message}"
    );
}

/// Codex disposition at f8c70626 (ruling 6a): a known linked entry whose read-back
/// can't name its link, missing or malformed, names its legs as possibly open.
#[test]
fn a_known_link_the_read_back_cant_name_fails_closed() {
    for client in [r#""#, r#","clOrdId":"""#, r#","clOrdId":"garbage""#] {
        let mut e = bracket(0.);
        let out = cancel(&mut e, &["1"]);
        let out = ok_cancel(&mut e, &out, 6.);
        let r = request(&out).clone();
        assert!(r.url.contains("ordId=1"), "{}", r.url);
        let row = format!(
            r#"{{"instId":"BTC-USDT-SWAP","ordId":"1"{client},"state":"canceled","accFillSz":"0","sz":"1","side":"buy","ordType":"limit"}}"#
        );
        reply(&mut e, &Action::Http(r), &envelope(&row), 6.);
        let out = prepared(&mut e, 6.);
        let message = failed(&out).unwrap_or_else(|| panic!("{client}: {out:?}"));
        assert!(
            message.contains("entry 1") && message.contains("may still be open"),
            "{client}: {message}"
        );
    }
}

/// Codex disposition at f8c70626 (ruling 6a): only a proven terminal leg state
/// resolves it. `pause` is active and is cancelled; an unknown state is named.
#[test]
fn only_a_terminal_leg_state_resolves_it() {
    let leg = |e: &mut Engine<Okx>, out: &[Action], mark: char, algo: &str, state: &str| {
        let r = request(out).clone();
        assert!(
            r.url.ends_with(&format!("algoClOrdId={LINK}{mark}")),
            "{}",
            r.url
        );
        let row = format!(
            r#"{{"instId":"BTC-USDT-SWAP","algoId":"{algo}","algoClOrdId":"{LINK}{mark}","state":"{state}","ordType":"conditional","side":"sell","reduceOnly":"true"}}"#
        );
        reply(e, &Action::Http(r), &envelope(&row), 6.);
        prepared(e, 6.)
    };
    // A paused stop-loss is still pending: it is cancelled.
    let mut e = bracket(0.);
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let out = entry_state(&mut e, &out, "canceled", "0");
    let out = leg(&mut e, &out, 's', "2", "pause");
    assert!(cancels_algo(&out, "2"));
    let out = ok_cancel(&mut e, &out, 7.);
    // A triggered take-profit is terminal: nothing to cancel.
    let out = leg(&mut e, &out, 't', "3", "effective");
    assert!(done(&out), "{out:?}");

    // An unknown or empty state proves nothing: the leg is named.
    for state in ["", "suspended"] {
        let mut e = bracket(0.);
        let out = cancel(&mut e, &["1"]);
        let out = ok_cancel(&mut e, &out, 6.);
        let out = entry_state(&mut e, &out, "canceled", "0");
        let out = leg(&mut e, &out, 's', "2", state);
        let out = leg(&mut e, &out, 't', "3", "canceled");
        let message = failed(&out).unwrap_or_else(|| panic!("{state}: {out:?}"));
        assert!(
            message.contains("stop-loss of cancelled entry 1")
                && message.contains("may still be open"),
            "{state}: {message}"
        );
    }
}

/// Codex FINDINGS at 919fa955 (ruling 6a): a negative fill is unreadable, so the
/// entry names its legs instead of reading as "not zero" and succeeding.
#[test]
fn a_negative_fill_names_the_legs() {
    let mut e = bracket(0.);
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let out = entry_state(&mut e, &out, "canceled", "-1");
    let message = failed(&out).unwrap_or_else(|| panic!("{out:?}"));
    assert!(
        message.contains("entry 1") && message.contains("may still be open"),
        "{message}"
    );
}

/// Codex FINDINGS at 0376c0e9 (ruling 6a): an order update can drop both the
/// placement acknowledgement and the client ID; the link this client placed
/// still drives the cascade.
#[test]
fn an_entry_whose_row_lost_its_client_id_still_cascades() {
    let mut e = trading_engine();
    e.handle(
        5.,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: vec![
                serde_json::from_str(
                    r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":38000,"stopLoss":30000,"takeProfit":45000}"#,
                )
                .unwrap(),
            ],
        }),
    );
    let out = prepared(&mut e, 5.);
    let placed = request(&out).clone();
    let body: serde_json::Value = serde_json::from_str(placed.body.as_deref().unwrap()).unwrap();
    let entry = body[0]["clOrdId"].as_str().unwrap().to_owned();
    reply(
        &mut e,
        &Action::Http(placed),
        &envelope(r#"{"ordId":"1","sCode":"0","sMsg":""}"#),
        5.5,
    );
    prepared(&mut e, 5.5);
    // The row arrives without its client ID. With a store row present, the
    // acknowledgement is not consulted, so only the remembered link can apply.
    e.store_mut()
        .set_orders(vec![order("1", OrderType::Limit, None, 0.)]);
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let r = request(&out).clone();
    assert!(
        r.url.contains("/api/v5/trade/order?") && r.url.contains("ordId=1"),
        "{}",
        r.url
    );
    let row = format!(
        r#"{{"instId":"BTC-USDT-SWAP","ordId":"1","clOrdId":"{entry}","state":"canceled","accFillSz":"0","sz":"1","side":"buy","ordType":"limit"}}"#
    );
    reply(&mut e, &Action::Http(r), &envelope(&row), 6.);
    let out = prepared(&mut e, 6.);
    assert!(
        request(&out)
            .url
            .ends_with(&format!("algoClOrdId={}s", &entry[..31])),
        "{}",
        request(&out).url
    );
}

/// Codex FINDINGS at b1ac5c75 (ruling 6): an update that gives the entry another
/// bracket's link can't redirect the cascade. The link this client placed
/// outranks it, so a read-back repeating the other link names the legs.
#[test]
fn a_conflicting_stored_link_never_redirects_the_cascade() {
    let mut e = trading_engine();
    e.handle(
        5.,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: vec![
                serde_json::from_str(
                    r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":38000,"stopLoss":30000,"takeProfit":45000}"#,
                )
                .unwrap(),
            ],
        }),
    );
    let out = prepared(&mut e, 5.);
    let placed = request(&out).clone();
    reply(
        &mut e,
        &Action::Http(placed),
        &envelope(r#"{"ordId":"1","sCode":"0","sMsg":""}"#),
        5.5,
    );
    prepared(&mut e, 5.5);
    let other = format!("{LINK}B");
    e.store_mut()
        .set_orders(vec![order("1", OrderType::Limit, Some(other.clone()), 0.)]);
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let r = request(&out).clone();
    let row = format!(
        r#"{{"instId":"BTC-USDT-SWAP","ordId":"1","clOrdId":"{other}","state":"canceled","accFillSz":"0","sz":"1","side":"buy","ordType":"limit"}}"#
    );
    reply(&mut e, &Action::Http(r), &envelope(&row), 6.);
    let out = prepared(&mut e, 6.);
    let message = failed(&out).unwrap_or_else(|| panic!("{out:?}"));
    assert!(
        message.contains("entry 1") && message.contains("may still be open"),
        "{message}"
    );
}

/// Lead, after 5160f6a1 (ruling 6a): an unfilled entry whose row has no client ID
/// may be another client's bracket, so its cancel reads it back once by ordId.
fn id_less_cancel(read_back: &str) -> Vec<Action> {
    let mut e = trading_engine();
    e.store_mut()
        .upsert_order(order("1", OrderType::Limit, None, 0.));
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let r = request(&out).clone();
    assert!(
        r.method == Method::Get
            && r.url.contains("/api/v5/trade/order?")
            && r.url.contains("ordId=1"),
        "{}",
        r.url
    );
    reply(&mut e, &Action::Http(r), read_back, 6.);
    prepared(&mut e, 6.)
}

#[test]
fn an_id_less_entry_whose_read_back_carries_a_link_cascades() {
    let row = format!(
        r#"{{"instId":"BTC-USDT-SWAP","ordId":"1","clOrdId":"{LINK}B","state":"canceled","accFillSz":"0","sz":"1","side":"buy","ordType":"limit"}}"#
    );
    let out = id_less_cancel(&envelope(&row));
    assert!(
        request(&out).url.ends_with(&format!("algoClOrdId={LINK}s")),
        "{}",
        request(&out).url
    );
}

#[test]
fn an_id_less_entry_whose_read_back_has_no_client_id_is_not_ours() {
    let row = r#"{"instId":"BTC-USDT-SWAP","ordId":"1","state":"canceled","accFillSz":"0","sz":"1","side":"buy","ordType":"limit"}"#;
    let out = id_less_cancel(&envelope(row));
    assert!(done(&out), "{out:?}");
    assert!(failed(&out).is_none(), "{out:?}");
}

#[test]
fn an_id_less_entry_whose_read_back_fails_names_its_legs() {
    let out =
        id_less_cancel(r#"{"code":"50001","msg":"Service temporarily unavailable","data":[]}"#);
    let message = failed(&out).unwrap_or_else(|| panic!("{out:?}"));
    assert!(
        message.contains("entry 1") && message.contains("may still be open"),
        "{message}"
    );
}

/// A cancel row that already shows the order's (empty) client ID needs no read.
#[test]
fn an_id_less_entry_whose_cancel_row_shows_no_client_id_is_not_read_back() {
    let mut e = trading_engine();
    e.store_mut()
        .upsert_order(order("1", OrderType::Limit, None, 0.));
    let out = cancel(&mut e, &["1"]);
    let r = request(&out).clone();
    reply(
        &mut e,
        &Action::Http(r),
        r#"{"code":"0","data":[{"ordId":"1","clOrdId":"","sCode":"0","sMsg":""}]}"#,
        6.,
    );
    let out = prepared(&mut e, 6.);
    assert!(done(&out), "{out:?}");
}

/// Codex FINDINGS at 5160f6a1 (ruling 6b): a read-back with another bracket's
/// link warns and keeps the placed link, so a retry can't adopt the stale store's.
#[test]
fn a_retry_after_a_conflicting_read_back_still_fails_closed() {
    let mut e = trading_engine();
    e.handle(
        5.,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: vec![
                serde_json::from_str(
                    r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":38000,"stopLoss":30000,"takeProfit":45000}"#,
                )
                .unwrap(),
            ],
        }),
    );
    let out = prepared(&mut e, 5.);
    let placed = request(&out).clone();
    reply(
        &mut e,
        &Action::Http(placed),
        &envelope(r#"{"ordId":"1","sCode":"0","sMsg":""}"#),
        5.5,
    );
    prepared(&mut e, 5.5);
    let other = format!("{LINK}B");
    e.store_mut()
        .set_orders(vec![order("1", OrderType::Limit, Some(other.clone()), 0.)]);
    let conflicting = format!(
        r#"{{"instId":"BTC-USDT-SWAP","ordId":"1","clOrdId":"{other}","state":"canceled","accFillSz":"0","sz":"1","side":"buy","ordType":"limit"}}"#
    );
    for attempt in 0..2 {
        let out = cancel(&mut e, &["1"]);
        let out = ok_cancel(&mut e, &out, 6.);
        let r = request(&out).clone();
        reply(&mut e, &Action::Http(r), &envelope(&conflicting), 6.);
        let out = prepared(&mut e, 6.);
        let message = failed(&out).unwrap_or_else(|| panic!("attempt {attempt}: {out:?}"));
        assert!(
            message.contains("may still be open"),
            "attempt {attempt}: {message}"
        );
    }
}

/// Places one take-profit-only bracket per price in a single command, accepts
/// the entry batch as ordIds `1..`, and returns the entries' client IDs with the
/// actions asking for the first leg write.
fn take_profit_ladder(e: &mut Engine<Okx>, prices: &[&str]) -> (Vec<String>, Vec<Action>) {
    e.handle(
        5.,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: prices
                .iter()
                .map(|price| {
                    serde_json::from_str(&format!(
                        r#"{{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":{price},"takeProfit":45000}}"#
                    ))
                    .unwrap()
                })
                .collect(),
        }),
    );
    let out = prepared(e, 5.);
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(request(&out).body.as_deref().unwrap()).unwrap();
    let entries: Vec<String> = rows
        .iter()
        .map(|row| row["clOrdId"].as_str().unwrap().to_owned())
        .collect();
    let acks: Vec<_> = (1..=prices.len())
        .map(|n| serde_json::json!({"ordId": n.to_string(), "sCode": "0", "sMsg": ""}))
        .collect();
    let action = Action::Http(request(&out).clone());
    reply(
        e,
        &action,
        &serde_json::json!({"code":"0","data":acks}).to_string(),
        5.5,
    );
    (entries, prepared(e, 5.5))
}

/// Cancels the ladder's entries, answering each entry read as cancelled unfilled
/// and each leg read with OKX's "Order does not exist", all inside the window.
fn cancel_ladder_with_absent_legs(e: &mut Engine<Okx>, entries: &[String]) -> Vec<Action> {
    let ids: Vec<String> = (1..=entries.len()).map(|n| n.to_string()).collect();
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let out = cancel(e, &ids);
    let mut out = ok_cancel(e, &out, 6.);
    loop {
        // An entry whose row hasn't arrived yet is cancelled on its own (TEAL-1306).
        if out
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.contains("cancel-batch-orders")))
        {
            out = ok_cancel(e, &out, 6.);
        }
        let Some(r) = out.iter().find_map(|a| match a {
            Action::Http(r) if r.method == Method::Get && !r.url.contains("orders-pending") => {
                Some(r.clone())
            }
            _ => None,
        }) else {
            break;
        };
        let body = if r.url.contains("/api/v5/trade/order?") {
            let id = r.url.split("ordId=").nth(1).unwrap();
            let client = &entries[id.parse::<usize>().unwrap() - 1];
            envelope(&format!(
                r#"{{"instId":"BTC-USDT-SWAP","ordId":"{id}","clOrdId":"{client}","state":"canceled","accFillSz":"0","side":"buy"}}"#
            ))
        } else {
            assert!(r.url.contains("/api/v5/trade/order-algo?"), "{}", r.url);
            r#"{"code":"51603","msg":"Order does not exist","data":[]}"#.into()
        };
        reply(e, &Action::Http(r), &body, 6.);
        out = prepared(e, 6.);
    }
    out
}

#[test]
fn a_leg_okx_refused_at_placement_is_absent_not_unknown() {
    // TEALSTREET-NEXT-ES8: a take-profit ladder whose first leg OKX refused, then
    // cancelled at once. The refused leg and the one never sent after it can't exist.
    let mut e = trading_engine();
    let (entries, out) = take_profit_ladder(&mut e, &["38000", "37000"]);
    let r = request(&out).clone();
    assert!(r.url.ends_with("/api/v5/trade/order-algo"), "{}", r.url);
    reply(
        &mut e,
        &Action::Http(r),
        r#"{"code":"1","msg":"","data":[{"algoId":"","sCode":"51279","sMsg":"TP trigger price cannot be lower than the last price"}]}"#,
        5.6,
    );
    let out = prepared(&mut e, 5.6);
    let error = out
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 7, error }) => Some(error.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("the refused leg ends the placement: {out:?}"));
    // The engine itself reports both take-profits as not placed.
    let legs: Vec<_> = error
        .elements
        .iter()
        .flat_map(|elements| elements.0.iter())
        .filter(|leg| {
            leg.element
                .client_order_id
                .as_deref()
                .is_some_and(|id| id.ends_with('t'))
        })
        .collect();
    assert_eq!(legs.len(), 2, "{error:?}");
    assert!(
        legs.iter().all(|leg| matches!(
            leg.result,
            safe_cex_engine::write_plan::ElementResult::NotSent { .. }
        )),
        "{error:?}"
    );
    let out = cancel_ladder_with_absent_legs(&mut e, &entries);
    assert!(failed(&out).is_none(), "{:?}", failed(&out));
    assert!(done(&out), "{out:?}");
}

#[test]
fn a_leg_placed_or_lost_and_not_yet_seen_is_still_named() {
    // Control: an accepted leg OKX doesn't show yet, a placement whose answer was
    // lost, or one a rate limit (50011) answered without proving it refused, may
    // still be open.
    for case in ["accepted", "lost", "rate limited"] {
        let mut e = trading_engine();
        let (entries, out) = take_profit_ladder(&mut e, &["38000"]);
        let r = request(&out).clone();
        match case {
            "accepted" => reply(
                &mut e,
                &Action::Http(r),
                &envelope(r#"{"algoId":"11","sCode":"0","sMsg":""}"#),
                5.6,
            ),
            "lost" => e.handle(
                5.6,
                Event::HttpFailed {
                    request: r.id,
                    error: "connection lost",
                },
            ),
            _ => reply(
                &mut e,
                &Action::Http(r),
                r#"{"code":"50011","msg":"Rate limit reached","data":[]}"#,
                5.6,
            ),
        }
        prepared(&mut e, 5.6);
        let out = cancel_ladder_with_absent_legs(&mut e, &entries);
        let message = failed(&out).expect("a leg that may exist is named");
        assert!(
            message.contains("take-profit of cancelled entry 1"),
            "{case}: {message}"
        );
    }
}

#[test]
fn a_refusal_whose_row_names_the_created_leg_is_unknown_not_absent() {
    // A failure whose row names the leg's algoId contradicts itself, at any HTTP
    // status and any row code: the leg may exist, so the placement is Unknown
    // and its cancel names it.
    for (status, body) in [
        (
            200,
            r#"{"code":"51000","msg":"Parameter error","data":[{"algoId":"11","sCode":"0","sMsg":""}]}"#,
        ),
        (
            400,
            r#"{"code":"51000","msg":"Parameter error","data":[{"algoId":"11","sCode":"0","sMsg":""}]}"#,
        ),
        (
            200,
            r#"{"code":"1","msg":"","data":[{"algoId":"11","sCode":"51279","sMsg":"TP trigger price cannot be lower than the last price"}]}"#,
        ),
        (
            200,
            r#"{"code":"2","msg":"","data":[{"algoId":"11","sCode":"51279","sMsg":"TP trigger price cannot be lower than the last price"}]}"#,
        ),
    ] {
        let mut e = trading_engine();
        let (entries, out) = take_profit_ladder(&mut e, &["38000"]);
        let r = request(&out).clone();
        e.handle(
            5.6,
            Event::HttpResponse {
                request: r.id,
                response: safe_cex_engine::Response {
                    status,
                    headers: "",
                    body,
                },
            },
        );
        let out = prepared(&mut e, 5.6);
        let outcome = out.iter().find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 7, error }) => Some(error.outcome),
            _ => None,
        });
        assert_eq!(
            outcome,
            Some(Some(Outcome::Unknown)),
            "{status} {body}: {out:?}"
        );
        let out = cancel_ladder_with_absent_legs(&mut e, &entries);
        let message = failed(&out).expect("a leg that may exist is named");
        assert!(
            message.contains("take-profit of cancelled entry 1"),
            "{status} {body}: {message}"
        );
    }
}

#[test]
fn only_a_row_refusing_the_leg_proves_it_absent() {
    // A whole-reply refusal with no row of its own for the leg proves nothing
    // about that leg's existence, however the outcome is classified.
    for body in [
        r#"{"code":"51000","msg":"Parameter error","data":[{"sCode":"0","sMsg":""}]}"#,
        r#"{"code":"51000","msg":"Parameter error","data":null}"#,
        r#"{"code":"51000","msg":"Parameter error"}"#,
    ] {
        let mut e = trading_engine();
        let (entries, out) = take_profit_ladder(&mut e, &["38000"]);
        let r = request(&out).clone();
        reply(&mut e, &Action::Http(r), body, 5.6);
        prepared(&mut e, 5.6);
        let out = cancel_ladder_with_absent_legs(&mut e, &entries);
        let message = failed(&out).expect("a leg that may exist is named");
        assert!(
            message.contains("take-profit of cancelled entry 1"),
            "{body}: {message}"
        );
    }
}

#[test]
fn independent_cleanup_survives_a_503_leg_cancel() {
    let mut e = bracket(0.);
    let out = cancel(&mut e, &["1"]);
    let out = ok_cancel(&mut e, &out, 6.);
    let out = entry_state(&mut e, &out, "canceled", "0");
    let out = leg_read(&mut e, &out, 's', Some("2"), 6.);
    let write = request(&out).clone();
    e.handle(
        7.,
        Event::HttpResponse {
            request: write.id,
            response: safe_cex_engine::Response {
                status: 503,
                headers: "",
                body: "Service Unavailable",
            },
        },
    );
    let out = prepared(&mut e, 7.);
    assert!(failed(&out).is_none(), "{out:?}");
    let out = leg_read(&mut e, &out, 't', Some("3"), 7.);
    assert!(cancels_algo(&out, "3"));
    let out = ok_cancel(&mut e, &out, 8.);
    let text = failed(&out).expect("original Unknown remains");
    assert!(text.contains("stop-loss"), "{text}");
    assert!(!text.contains("take-profit"), "{text}");
}
