//! TEAL-19 (option c): cancelling an entry that has not filled at all also
//! cancels its attached TP/SL; a partly filled entry keeps them. USD-M and
//! COIN-M place those legs as standalone algo orders sharing the entry's link.
use support::Options;
mod support;

use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::{Command, Event, Method, Outcome};
use support::Harness;

const SYMBOL_CONFIG: &str = r#"[{"symbol":"BTCUSDT","marginType":"CROSSED","isAutoAddMargin":false,"leverage":20,"maxNotionalValue":"$1000000"}]"#;
const ACCOUNT: &str = r#"{"totalInitialMargin":"0","totalWalletBalance":"1000","availableBalance":"1000","assets":[{"asset":"USDT","walletBalance":"1000.0","unrealizedProfit":"0","marginBalance":"1000.0","maintMargin":"0","initialMargin":"0","availableBalance":"1000.0","updateTime":1}],"positions":[]}"#;
/// A bracket stem as this build places it: the broker prefix, 21 random
/// characters, then `LK` and the write count `02` at characters 32–35.
const LINK: &str = "x-s3vFFRQpAbCdEfGhIjKlMnOpQrStULK02";
/// Long enough after the entry's creation that no leg can still be in flight.
const SETTLED_MS: f64 = 200_000.0;

fn entry_row(client: &str, filled: &str) -> String {
    format!(
        r#"{{"avgPrice":"0","clientOrderId":"{client}","cumQuote":"0","executedQty":"{filled}","orderId":77,"origQty":"0.010","origType":"LIMIT","price":"90","reduceOnly":false,"side":"BUY","positionSide":"{side}","status":"NEW","stopPrice":"0","closePosition":false,"symbol":"BTCUSDT","time":1,"timeInForce":"GTC","type":"LIMIT","updateTime":1,"workingType":"CONTRACT_PRICE","priceProtect":false}}"#,
        side = "BOTH"
    )
}

fn ready_with(hedged: bool, client: &str, filled: &str) -> Harness {
    ready_with_algos(hedged, client, filled, "[]")
}

fn ready_with_algos(hedged: bool, client: &str, filled: &str, algos: &str) -> Harness {
    let mut row = entry_row(client, filled);
    if hedged {
        row = row.replace(r#""positionSide":"BOTH""#, r#""positionSide":"LONG""#);
    }
    ready_with_rows(hedged, &format!("[{row}]"), algos)
}

fn ready_with_rows(hedged: bool, rows: &str, algos: &str) -> Harness {
    ready_from(
        Options {
            key: Some("api-key".into()),
            secret: Some("secret".into()),
            ..Options::default()
        },
        hedged,
        rows,
        algos,
    )
}

fn ready_from(options: Options, hedged: bool, rows: &str, algos: &str) -> Harness {
    let mut h = Harness::started(options);
    h.respond("/fapi/v1/exchangeInfo", 200, support::EXCHANGE_INFO);
    h.respond("/fapi/v1/leverageBracket", 200, r#"[{"symbol":"BTCUSDT","brackets":[{"bracket":1,"initialLeverage":125,"notionalCap":50000}]}]"#);
    h.respond("/fapi/v1/ticker/24hr", 200, support::DAILY);
    h.respond("/fapi/v1/ticker/bookTicker", 200, support::BOOK_TICKERS);
    h.respond("/fapi/v1/premiumIndex", 200, support::PREMIUM);
    h.respond(
        "/fapi/v1/listenKey",
        200,
        r#"{"listenKey":"pqia91ma19a5s61cv6a81va65sdf19v8a65a1a5s61cv6a81va65sdf19v8a65a1"}"#,
    );
    h.respond(
        "/fapi/v1/positionSide/dual",
        200,
        &format!(r#"{{"dualSidePosition":{hedged}}}"#),
    );
    h.respond("/fapi/v3/positionRisk", 200, "[]");
    h.respond("/fapi/v1/symbolConfig", 200, SYMBOL_CONFIG);
    h.respond("/fapi/v3/account", 200, ACCOUNT);
    h.respond("/fapi/v1/openOrders", 200, rows);
    h.respond("/fapi/v1/openAlgoOrders", 200, algos);
    for path in ["/public/ws", "/market/ws", "/private/ws"] {
        let socket = h.socket(path).unwrap();
        h.event(Event::WsOpened { socket });
    }
    h.answer_open_reads();
    h.requests.clear();
    h
}

fn ready(client: &str) -> Harness {
    ready_with(false, client, "0")
}

fn param(url: &str, name: &str) -> Option<String> {
    url.split_once('?')?
        .1
        .split('&')
        .find_map(|pair| pair.strip_prefix(&format!("{name}=")))
        .map(str::to_owned)
}

fn cancel(h: &mut Harness, command: u32) {
    h.event(Event::Command(Command::CancelOrders {
        command,
        ids: vec!["77".into()],
    }));
}

fn cancel_ack(filled: &str) -> String {
    format!(
        r#"{{"symbol":"BTCUSDT","orderId":77,"clientOrderId":"{LINK}B","origQty":"0.010","executedQty":"{filled}","status":"CANCELED","side":"BUY","positionSide":"BOTH","type":"LIMIT","updateTime":2}}"#
    )
}

/// Binance's own row for the entry after the cancel (`GET /fapi/v1/order`).
fn read_back(status: &str, filled: &str, position_side: &str) -> String {
    format!(
        r#"{{"avgPrice":"0","clientOrderId":"{LINK}B","cumQuote":"0","executedQty":"{filled}","orderId":77,"origQty":"0.010","origType":"LIMIT","price":"90","reduceOnly":false,"side":"BUY","positionSide":"{position_side}","status":"{status}","stopPrice":"0","closePosition":false,"symbol":"BTCUSDT","time":1,"timeInForce":"GTC","type":"LIMIT","updateTime":2,"workingType":"CONTRACT_PRICE","priceProtect":false}}"#
    )
}

fn algo_row(algo: u64, mark: char, kind: &str, reduce_only: bool, position_side: &str) -> String {
    format!(
        r#"{{"algoId":{algo},"clientAlgoId":"{LINK}{mark}","algoType":"CONDITIONAL","orderType":"{kind}","symbol":"BTCUSDT","side":"SELL","positionSide":"{position_side}","timeInForce":"GTC","quantity":"0.010","algoStatus":"NEW","triggerPrice":"80","price":"0","workingType":"MARK_PRICE","reduceOnly":{reduce_only},"closePosition":false,"createTime":1}}"#
    )
}

/// The entry cancel, then Binance's read-back of it.
fn cancel_and_read(h: &mut Harness, command: u32, status: &str, filled: &str) {
    cancel(h, command);
    let entry = h.take("/fapi/v1/order");
    assert_eq!(entry.method, Method::Delete);
    assert_eq!(param(&entry.url, "orderId").as_deref(), Some("77"));
    h.reply(entry.id, 200, "", &cancel_ack("0"));
    let read = h.take("/fapi/v1/order");
    assert_eq!(read.method, Method::Get, "{}", read.url);
    assert_eq!(param(&read.url, "orderId").as_deref(), Some("77"));
    assert_eq!(param(&read.url, "symbol").as_deref(), Some("BTCUSDT"));
    h.reply(read.id, 200, "", &read_back(status, filled, "BOTH"));
}

/// The read of one linked leg by its client algo ID.
fn take_leg_read(h: &mut Harness, mark: char) -> safe_cex_engine::HttpRequest {
    let read = h.take("/fapi/v1/algoOrder");
    assert_eq!(read.method, Method::Get, "{}", read.url);
    assert_eq!(
        param(&read.url, "clientAlgoId"),
        Some(format!("{LINK}{mark}")),
        "{}",
        read.url
    );
    read
}

fn take_leg_cancel(h: &mut Harness, algo: u64) -> safe_cex_engine::HttpRequest {
    let cancel = h.take("/fapi/v1/algoOrder");
    assert_eq!(cancel.method, Method::Delete, "{}", cancel.url);
    assert_eq!(param(&cancel.url, "algoId"), Some(algo.to_string()));
    cancel
}

fn no_writes(h: &Harness) -> bool {
    h.requests
        .iter()
        .all(|r| r.method == Method::Get && !r.url.contains("algoOrder?"))
}

#[test]
fn a_bracket_entry_and_its_legs_share_one_link() {
    let mut h = ready("plain");
    h.event(Event::Command(Command::PlaceOrders {
        command: 7,
        orders: serde_json::from_str(
            r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.01,"price":90,"stopLoss":80,"takeProfit":120}]"#,
        )
        .unwrap(),
    }));
    let entry = h.take("/fapi/v1/order");
    let id = param(&entry.url, "newClientOrderId").unwrap();
    assert_eq!(id.len(), 36, "{id}");
    assert!(id.starts_with("x-s3vFFRQp"), "{id}");
    // One entry write, then its SL and TP: two writes follow the entry's own.
    assert_eq!(&id[31..36], "LK02B", "{id}");
    let stem = &id[..35];
    h.reply(
        entry.id,
        200,
        "",
        r#"{"orderId":101,"symbol":"BTCUSDT","status":"NEW"}"#,
    );
    let sl = h.take("/fapi/v1/algoOrder");
    assert_eq!(
        param(&sl.url, "clientAlgoId"),
        Some(format!("{stem}s")),
        "{}",
        sl.url
    );
    h.reply(sl.id, 200, "", r#"{"algoId":201}"#);
    let tp = h.take("/fapi/v1/algoOrder");
    assert_eq!(param(&tp.url, "clientAlgoId"), Some(format!("{stem}t")));
    h.reply(tp.id, 200, "", r#"{"algoId":202}"#);
    assert_eq!(h.result(7), Some(&Ok(r#"["101","201","202"]"#.to_owned())));
}

#[test]
fn a_ladder_links_each_single_lot_entry_and_counts_its_later_writes() {
    let mut h = ready("plain");
    h.event(Event::Command(Command::PlaceOrders {
        command: 7,
        orders: serde_json::from_str(
            r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.01,"price":90,"stopLoss":80},
                {"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.01,"price":89,"takeProfit":120}]"#,
        )
        .unwrap(),
    }));
    let batch = h.take("/fapi/v1/batchOrders");
    let body = urlencoding_decode(&param(&batch.url, "batchOrders").unwrap());
    let ids: Vec<String> = serde_json::from_str::<Vec<serde_json::Value>>(&body)
        .unwrap()
        .iter()
        .map(|o| o["newClientOrderId"].as_str().unwrap().to_owned())
        .collect();
    // One batch holds both entries; the first's SL is the next write and the
    // second's TP the one after.
    assert_eq!(&ids[0][31..], "LK01S", "{ids:?}");
    assert_eq!(&ids[1][31..], "LK02T", "{ids:?}");
}

fn urlencoding_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            out.push(u8::from_str_radix(&value[index + 1..index + 3], 16).unwrap());
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

#[test]
fn a_caller_id_in_the_link_namespace_is_refused() {
    let mut h = ready("plain");
    h.event(Event::Command(Command::PlaceOrders {
        command: 7,
        orders: serde_json::from_str(&format!(
            r#"[{{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.01,"price":90,"clientOrderId":"{LINK}B"}}]"#
        ))
        .unwrap(),
    }));
    assert!(h.requests.iter().all(|r| r.method == Method::Get));
    let (_, error) = h.failures.last().expect("refused");
    assert_eq!(error.outcome, Some(Outcome::NotSent));
}

#[test]
fn cancelling_an_unfilled_linked_entry_cancels_both_legs() {
    let mut h = ready(&format!("{LINK}B"));
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    let sl = take_leg_read(&mut h, 's');
    h.reply(
        sl.id,
        200,
        "",
        &algo_row(201, 's', "STOP_MARKET", true, "BOTH"),
    );
    let cancel = take_leg_cancel(&mut h, 201);
    h.reply(
        cancel.id,
        200,
        "",
        r#"{"algoId":201,"code":"200","msg":"success"}"#,
    );
    let tp = take_leg_read(&mut h, 't');
    h.reply(
        tp.id,
        200,
        "",
        &algo_row(202, 't', "TAKE_PROFIT_MARKET", true, "BOTH"),
    );
    let cancel = take_leg_cancel(&mut h, 202);
    h.reply(
        cancel.id,
        200,
        "",
        r#"{"algoId":202,"code":"200","msg":"success"}"#,
    );
    assert!(
        matches!(h.result(9), Some(Ok(_))),
        "{:?} {:?}",
        h.result(9),
        h.failures
    );
    assert_eq!(
        h.engine.store().order("77").unwrap().status,
        OrderStatus::Canceled
    );
}

#[test]
fn a_hedge_mode_leg_closes_through_the_entrys_position_side() {
    let mut h = ready_with(true, &format!("{LINK}S"), "0");
    h.now += SETTLED_MS;
    cancel(&mut h, 9);
    let entry = h.take("/fapi/v1/order");
    h.reply(entry.id, 200, "", &cancel_ack("0").replace("BOTH", "LONG"));
    let read = h.take("/fapi/v1/order");
    h.reply(
        read.id,
        200,
        "",
        &read_back("CANCELED", "0", "LONG").replace(&format!("{LINK}B"), &format!("{LINK}S")),
    );
    let sl = take_leg_read(&mut h, 's');
    h.reply(
        sl.id,
        200,
        "",
        &algo_row(201, 's', "STOP_MARKET", false, "LONG"),
    );
    let cancel = take_leg_cancel(&mut h, 201);
    h.reply(
        cancel.id,
        200,
        "",
        r#"{"algoId":201,"code":"200","msg":"success"}"#,
    );
    assert!(matches!(h.result(9), Some(Ok(_))), "{:?}", h.failures);
    // An SL-only entry names no take-profit, so none is read.
    assert!(no_writes(&h), "{:?}", h.paths());
}

/// A partly filled entry keeps its legs, and the command says so.
fn assert_kept_for_fill(h: &Harness) {
    assert!(no_writes(h), "{:?}", h.paths());
    let (_, error) = h.failures.last().expect("the kept legs are reported");
    let text = error.legacy_text();
    assert!(
        text.contains("entry 77 was partly filled (0.004) before it was cancelled"),
        "{text}"
    );
    assert!(
        text.contains("its stop-loss and take-profit stay open"),
        "{text}"
    );
}

#[test]
fn a_fill_in_the_read_back_keeps_the_legs() {
    let mut h = ready(&format!("{LINK}B"));
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0.004");
    assert_kept_for_fill(&h);
    let entry = h.engine.store().order("77").unwrap();
    assert_eq!(entry.filled, 0.004);
    assert_eq!(entry.status, OrderStatus::Canceled);
}

#[test]
fn a_fill_only_the_read_back_shows_after_an_unknown_order_cancel_reaches_the_store() {
    let mut h = ready(&format!("{LINK}B"));
    h.now += SETTLED_MS;
    cancel(&mut h, 9);
    let entry = h.take("/fapi/v1/order");
    assert_eq!(entry.method, Method::Delete);
    h.reply(
        entry.id,
        400,
        "",
        r#"{"code":-2011,"msg":"Unknown order sent."}"#,
    );
    let read = h.take("/fapi/v1/order");
    assert_eq!(read.method, Method::Get, "{}", read.url);
    h.reply(read.id, 200, "", &read_back("CANCELED", "0.004", "BOTH"));
    assert_kept_for_fill(&h);
    let entry = h.engine.store().order("77").unwrap();
    assert_eq!(entry.filled, 0.004);
    assert!(
        (entry.remaining - 0.006).abs() < 1e-12,
        "{}",
        entry.remaining
    );
}

#[test]
fn only_a_finished_leg_status_counts_as_resolved() {
    for status in ["CANCELED", "EXPIRED", "REJECTED", "FINISHED"] {
        let mut h = ready(&format!("{LINK}B"));
        h.now += SETTLED_MS;
        cancel_and_read(&mut h, 9, "CANCELED", "0");
        let sl = take_leg_read(&mut h, 's');
        h.reply(
            sl.id,
            200,
            "",
            &algo_row(201, 's', "STOP_MARKET", true, "BOTH").replace("NEW", status),
        );
        let tp = take_leg_read(&mut h, 't');
        h.reply(
            tp.id,
            200,
            "",
            &algo_row(202, 't', "TAKE_PROFIT_MARKET", true, "BOTH").replace("NEW", "CANCELED"),
        );
        assert!(no_writes(&h), "{status}: {:?}", h.paths());
        assert!(
            matches!(h.result(9), Some(Ok(_))),
            "{status}: {:?}",
            h.failures
        );
    }
}

/// An SL-only entry 77 whose held SL leg 201 Binance reads back with `leg`.
fn cancel_sl_only_entry_with_held_leg(leg: &str) -> Harness {
    let held = algo_row(201, 's', "STOP_MARKET", true, "BOTH");
    let mut h = ready_with_algos(false, &format!("{LINK}S"), "0", &format!("[{held}]"));
    assert_eq!(
        h.engine.store().order("201").map(|order| order.status),
        Some(OrderStatus::Open)
    );
    h.now += SETTLED_MS;
    cancel(&mut h, 9);
    let entry = h.take("/fapi/v1/order");
    h.reply(
        entry.id,
        200,
        "",
        &cancel_ack("0").replace("LK02B", "LK02S"),
    );
    let read = h.take("/fapi/v1/order");
    h.reply(
        read.id,
        200,
        "",
        &read_back("CANCELED", "0", "BOTH").replace("LK02B", "LK02S"),
    );
    let sl = take_leg_read(&mut h, 's');
    if leg.contains("algoId") {
        h.reply(sl.id, 200, "", leg);
    } else {
        h.reply(sl.id, 400, "", leg);
    }
    assert!(no_writes(&h), "{:?}", h.paths());
    assert!(
        matches!(h.result(9), Some(Ok(_))),
        "{:?} {:?}",
        h.result(9),
        h.failures
    );
    h
}

#[test]
fn a_terminal_leg_read_ends_its_held_row_as_the_private_stream_would() {
    for (status, ended) in [
        ("CANCELED", OrderStatus::Canceled),
        ("EXPIRED", OrderStatus::Canceled),
        ("REJECTED", OrderStatus::Canceled),
        ("FINISHED", OrderStatus::Closed),
    ] {
        let leg = algo_row(201, 's', "STOP_MARKET", true, "BOTH").replace("NEW", status);
        let h = cancel_sl_only_entry_with_held_leg(&leg);
        assert_eq!(
            h.engine.store().order("201").map(|order| order.status),
            Some(ended),
            "{status}"
        );
    }
}

/// Nothing else may happen on a quiet account, so that answer itself asks for the list.
#[test]
fn a_leg_binance_no_longer_finds_is_followed_by_a_list_read() {
    let mut h =
        cancel_sl_only_entry_with_held_leg(r#"{"code":-2013,"msg":"Order does not exist."}"#);
    assert!(!h.has_request("/fapi/v1/openAlgoOrders"));
    h.advance(10_000.0);
    assert!(h.has_request("/fapi/v1/openAlgoOrders"), "{:?}", h.paths());
}

#[test]
fn a_settled_missing_leg_leaves_its_held_row_to_the_orders_snapshot() {
    let mut h =
        cancel_sl_only_entry_with_held_leg(r#"{"code":-2013,"msg":"Order does not exist."}"#);
    // No native identity came back, so nothing is ended by the read itself.
    assert_eq!(
        h.engine.store().order("201").map(|order| order.status),
        Some(OrderStatus::Open)
    );
    // The next snapshot, not one fenced by the cascade, settles it. The clock's jump past the
    // entry's age idled the stream out, so that is the one its reopening asks for.
    h.advance(10_000.0);
    h.respond("/fapi/v1/listenKey", 200, r#"{"listenKey":"reopened"}"#);
    let socket = h.socket("/private/ws").unwrap();
    h.event(Event::WsOpened { socket });
    while h.has_request("/fapi/v1/openAlgoOrders") {
        h.respond("/fapi/v1/openOrders", 200, "[]");
        h.respond("/fapi/v1/openAlgoOrders", 200, "[]");
    }
    assert!(
        h.engine
            .store()
            .order("201")
            .is_none_or(|order| order.status != OrderStatus::Open),
        "{:?}",
        h.engine.store().order("201").map(|order| order.status)
    );
}

#[test]
fn a_pm_terminal_leg_read_ends_its_held_row_by_its_client_algo_id() {
    let leg = format!("{PM_LINK}s");
    // A read naming another algo under the leg's client ID ends only that algo:
    // the held row bound to 301 is left for the open-orders snapshot to decide.
    for (algo, status, ended) in [
        (301, "CANCELED", OrderStatus::Canceled),
        (301, "FINISHED", OrderStatus::Closed),
        (399, "CANCELED", OrderStatus::Open),
    ] {
        let held = algo_row(301, 's', "STOP_MARKET", true, "BOTH").replace(LINK, PM_LINK);
        let mut h = pm_ready_with_algos(&format!("[{held}]"));
        assert_eq!(
            h.engine.store().order(&leg).map(|order| order.status),
            Some(OrderStatus::Open)
        );
        h.now += SETTLED_MS;
        let entry = format!("{PM_LINK}S");
        h.event(Event::Command(Command::CancelOrders {
            command: 9,
            ids: vec![entry.clone()],
        }));
        let cancel = h.take("/papi/v1/um/order");
        h.reply(
            cancel.id,
            200,
            "",
            &format!(r#"{{"symbol":"BTCUSDT","orderId":77,"clientOrderId":"{entry}","origQty":"0.010","executedQty":"0","status":"CANCELED"}}"#),
        );
        let read = h.take("/papi/v1/um/order");
        h.reply(
            read.id,
            200,
            "",
            &read_back("CANCELED", "0", "BOTH").replace(&format!("{LINK}B"), &entry),
        );
        let read = h.take("/papi/v1/um/algo/algoOrder");
        let answer = held
            .replace("NEW", status)
            .replace(r#""algoId":301"#, &format!(r#""algoId":{algo}"#));
        h.reply(read.id, 200, "", &answer);
        assert!(no_writes(&h), "{status}: {:?}", h.paths());
        assert!(
            matches!(h.result(9), Some(Ok(_))),
            "{status}: {:?}",
            h.failures
        );
        assert_eq!(
            h.engine.store().order(&leg).map(|order| order.status),
            Some(ended),
            "{algo} {status}"
        );
    }
}

#[test]
fn a_triggering_or_triggered_leg_is_named_not_resolved() {
    for status in ["TRIGGERING", "TRIGGERED", "PAUSED"] {
        let mut h = ready(&format!("{LINK}B"));
        h.now += SETTLED_MS;
        cancel_and_read(&mut h, 9, "CANCELED", "0");
        let sl = take_leg_read(&mut h, 's');
        h.reply(
            sl.id,
            200,
            "",
            &algo_row(201, 's', "STOP_MARKET", true, "BOTH").replace("NEW", status),
        );
        let tp = take_leg_read(&mut h, 't');
        h.reply(
            tp.id,
            200,
            "",
            &algo_row(202, 't', "TAKE_PROFIT_MARKET", true, "BOTH").replace("NEW", "CANCELED"),
        );
        assert!(no_writes(&h), "{status}: {:?}", h.paths());
        let (_, error) = h.failures.last().expect("the leg is named");
        let text = error.legacy_text();
        assert!(
            text.contains("stop-loss of cancelled entry 77")
                && text.contains(&format!("its status is {status}")),
            "{status}: {text}"
        );
    }
}

#[test]
fn a_fill_already_in_the_store_reads_nothing_and_keeps_the_legs() {
    let mut h = ready_with(false, &format!("{LINK}B"), "0.004");
    cancel(&mut h, 9);
    let entry = h.take("/fapi/v1/order");
    h.reply(entry.id, 200, "", &cancel_ack("0.004"));
    assert!(!h.has_request("/fapi/v1/order"), "{:?}", h.paths());
    assert!(!h.has_request("algoOrder"), "{:?}", h.paths());
    assert!(matches!(h.result(9), Some(Ok(_))), "{:?}", h.failures);
}

#[test]
fn an_unlinked_entry_cancels_as_before() {
    let mut h = ready("plain");
    cancel(&mut h, 9);
    let entry = h.take("/fapi/v1/order");
    h.reply(entry.id, 200, "", &cancel_ack("0"));
    assert!(!h.has_request("/fapi/v1/order"), "{:?}", h.paths());
    assert!(matches!(h.result(9), Some(Ok(_))), "{:?}", h.failures);
}

#[test]
fn a_refused_leg_cancel_names_the_leg() {
    let mut h = ready(&format!("{LINK}B"));
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    let sl = take_leg_read(&mut h, 's');
    h.reply(
        sl.id,
        200,
        "",
        &algo_row(201, 's', "STOP_MARKET", true, "BOTH"),
    );
    let cancel = take_leg_cancel(&mut h, 201);
    h.reply(
        cancel.id,
        400,
        "",
        r#"{"code":-4001,"msg":"Price less than 0."}"#,
    );
    let tp = take_leg_read(&mut h, 't');
    h.reply(
        tp.id,
        200,
        "",
        &algo_row(202, 't', "TAKE_PROFIT_MARKET", true, "BOTH"),
    );
    let tp = take_leg_cancel(&mut h, 202);
    h.reply(tp.id, 200, "", r#"{"algoId":202,"code":200}"#);
    let (_, error) = h.failures.last().expect("failed");
    let text = error.legacy_text();
    assert!(
        text.contains("stop-loss leg 201 of cancelled entry 77"),
        "{text}"
    );
    assert!(!text.contains("take-profit"), "{text}");
    assert!(!text.contains("not checked"), "{text}");
    assert_eq!(
        h.engine.store().order("77").unwrap().status,
        OrderStatus::Canceled
    );
}

#[test]
fn a_recent_entrys_missing_leg_is_named_and_an_old_ones_is_not() {
    for (age, named) in [(0.0, true), (SETTLED_MS, false)] {
        let mut h = ready(&format!("{LINK}B"));
        h.now += age;
        cancel_and_read(&mut h, 9, "CANCELED", "0");
        for mark in ['s', 't'] {
            let leg = take_leg_read(&mut h, mark);
            h.reply(
                leg.id,
                400,
                "",
                r#"{"code":-2013,"msg":"Order does not exist."}"#,
            );
        }
        if named {
            let (_, error) = h.failures.last().expect("failed");
            let text = error.legacy_text();
            assert!(text.contains("stop-loss of cancelled entry 77"), "{text}");
            assert!(text.contains("take-profit of cancelled entry 77"), "{text}");
        } else {
            assert!(matches!(h.result(9), Some(Ok(_))), "{:?}", h.failures);
        }
    }
}

#[test]
fn a_failed_read_back_names_the_legs_left_open() {
    for status in [500, 200] {
        let mut h = ready(&format!("{LINK}B"));
        h.now += SETTLED_MS;
        cancel(&mut h, 9);
        let entry = h.take("/fapi/v1/order");
        h.reply(entry.id, 200, "", &cancel_ack("0"));
        let read = h.take("/fapi/v1/order");
        let body = if status == 200 {
            read_back("NEW", "0", "BOTH")
        } else {
            r#"{"code":-1001,"msg":"Internal error"}"#.to_owned()
        };
        h.reply(read.id, status, "", &body);
        assert!(no_writes(&h), "{:?}", h.paths());
        let (_, error) = h.failures.last().expect("failed");
        let text = error.legacy_text();
        assert!(
            text.contains("couldn’t confirm entry 77 was cancelled unfilled"),
            "{text}"
        );
        // A read writes nothing: the entry cancel itself is still proven.
        assert_ne!(error.outcome, Some(Outcome::Unknown), "{text}");
        assert_eq!(
            h.engine.store().order("77").unwrap().status,
            OrderStatus::Canceled
        );
    }
}

#[test]
fn a_leg_whose_row_does_not_match_the_entry_is_named_not_cancelled() {
    let mut h = ready(&format!("{LINK}B"));
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    let sl = take_leg_read(&mut h, 's');
    // Same side as the entry: not its protection.
    h.reply(
        sl.id,
        200,
        "",
        &algo_row(201, 's', "STOP_MARKET", true, "BOTH").replace("SELL", "BUY"),
    );
    let tp = take_leg_read(&mut h, 't');
    h.reply(
        tp.id,
        200,
        "",
        &algo_row(202, 't', "TAKE_PROFIT_MARKET", true, "BOTH").replace("NEW", "CANCELED"),
    );
    assert!(no_writes(&h), "{:?}", h.paths());
    let (_, error) = h.failures.last().expect("failed");
    assert!(
        error
            .legacy_text()
            .contains("stop-loss of cancelled entry 77"),
        "{}",
        error.legacy_text()
    );
}

#[test]
fn a_503_leg_cancel_keeps_unknown_and_cleans_its_sibling() {
    let mut h = ready(&format!("{LINK}B"));
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    let sl = take_leg_read(&mut h, 's');
    h.reply(
        sl.id,
        200,
        "",
        &algo_row(201, 's', "STOP_MARKET", true, "BOTH"),
    );
    let cancel = take_leg_cancel(&mut h, 201);
    h.reply(cancel.id, 503, "", "Service Unavailable");
    assert!(
        h.failures.is_empty(),
        "cleanup must finish before terminal: {:?}",
        h.failures
    );
    let tp = take_leg_read(&mut h, 't');
    h.reply(
        tp.id,
        200,
        "",
        &algo_row(202, 't', "TAKE_PROFIT_MARKET", true, "BOTH"),
    );
    let tp_cancel = take_leg_cancel(&mut h, 202);
    h.reply(
        tp_cancel.id,
        200,
        "",
        r#"{"algoId":202,"code":"200","msg":"success"}"#,
    );
    let (_, error) = h.failures.last().expect("failed");
    let text = error.legacy_text();
    assert!(
        text.contains("stop-loss leg 201 of cancelled entry 77"),
        "{text}"
    );
    assert!(
        !text.contains("take-profit"),
        "confirmed TP needs no warning: {text}"
    );
    assert!(
        text.contains("Check your open orders and cancel it if it’s still there"),
        "{text}"
    );
    assert_eq!(error.outcome, Some(Outcome::Unknown));
}

/// PM's client IDs run to 32 characters: the stem is 31, then the mark.
const PM_LINK: &str = "x-s3vFFRQpAbCdEfGhIjKlMnOpQLK02";

fn pm_ready() -> Harness {
    pm_ready_with_algos("[]")
}

fn pm_ready_with_algos(algos: &str) -> Harness {
    pm_ready_for_entry(algos, 'S')
}

fn pm_ready_for_entry(algos: &str, mark: char) -> Harness {
    let mut h = Harness::started(Options {
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        portfolio_margin: true,
        ..Options::default()
    });
    h.respond("/fapi/v1/exchangeInfo", 200, support::EXCHANGE_INFO);
    h.respond(
        "/papi/v1/um/leverageBracket",
        200,
        r#"[{"symbol":"BTCUSDT","brackets":[{"bracket":1,"initialLeverage":125}]}]"#,
    );
    h.respond("/fapi/v1/ticker/24hr", 200, support::DAILY);
    h.respond("/fapi/v1/ticker/bookTicker", 200, support::BOOK_TICKERS);
    h.respond("/fapi/v1/premiumIndex", 200, support::PREMIUM);
    h.respond("/papi/v1/listenKey", 200, r#"{"listenKey":"pmkey"}"#);
    h.respond(
        "/papi/v1/um/positionSide/dual",
        200,
        r#"{"dualSidePosition":false}"#,
    );
    h.respond("/papi/v1/um/positionRisk", 200, "[]");
    h.respond("/papi/v1/um/symbolConfig", 200, SYMBOL_CONFIG);
    h.respond("/papi/v1/balance", 200, r#"[{"asset":"USDT","totalWalletBalance":"1000.0","crossMarginAsset":"0","crossMarginBorrowed":"0","crossMarginFree":"1000.0","crossMarginInterest":"0","crossMarginLocked":"0","umWalletBalance":"1000.0","umUnrealizedPNL":"0","cmWalletBalance":"0","cmUnrealizedPNL":"0","updateTime":0,"negativeBalance":"0"}]"#);
    let row = entry_row(&format!("{PM_LINK}{mark}"), "0");
    h.respond("/papi/v1/um/openOrders", 200, &format!("[{row}]"));
    h.respond("/papi/v1/um/algo/openAlgoOrders", 200, algos);
    for path in ["/public/ws", "/market/ws", "/pm/ws"] {
        let socket = h.socket(path).unwrap();
        h.event(Event::WsOpened { socket });
    }
    h.answer_open_reads();
    h.requests.clear();
    h
}

#[test]
fn pm_links_a_bracket_within_its_32_character_ids() {
    let mut h = pm_ready();
    h.event(Event::Command(Command::PlaceOrders {
        command: 7,
        orders: serde_json::from_str(
            r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.01,"price":90,"stopLoss":80,"takeProfit":120}]"#,
        )
        .unwrap(),
    }));
    let entry = h.take("/papi/v1/um/order");
    let id = param(&entry.url, "newClientOrderId").unwrap();
    assert_eq!(id.len(), 32, "{id}");
    assert_eq!(&id[27..], "LK02B", "{id}");
    h.reply(
        entry.id,
        200,
        "",
        &format!(r#"{{"orderId":101,"symbol":"BTCUSDT","status":"NEW","clientOrderId":"{id}"}}"#),
    );
    let sl = h.take("/papi/v1/um/algo/order");
    assert_eq!(
        param(&sl.url, "clientAlgoId"),
        Some(format!("{}s", &id[..31]))
    );
}

#[test]
fn pm_cancels_an_unfilled_entrys_leg_and_proves_it_by_its_own_read() {
    // A recent entry: its private stream stays live through the settle wait.
    let mut h = pm_ready();
    pm_cancel_cascades_its_leg(&mut h);
}

/// Cancels PM entry 77, whose stop-loss leg the cascade cancels and proves.
fn pm_cancel_cascades_its_leg(h: &mut Harness) {
    let entry = format!("{PM_LINK}S");
    h.event(Event::Command(Command::CancelOrders {
        command: 9,
        ids: vec![entry.clone()],
    }));
    let cancel = h.take("/papi/v1/um/order");
    assert_eq!(cancel.method, Method::Delete);
    assert_eq!(param(&cancel.url, "origClientOrderId"), Some(entry.clone()));
    h.reply(
        cancel.id,
        200,
        "",
        &format!(r#"{{"symbol":"BTCUSDT","orderId":77,"clientOrderId":"{entry}","origQty":"0.010","executedQty":"0","status":"CANCELED"}}"#),
    );
    let read = h.take("/papi/v1/um/order");
    assert_eq!(read.method, Method::Get, "{}", read.url);
    assert_eq!(param(&read.url, "origClientOrderId"), Some(entry.clone()));
    h.reply(
        read.id,
        200,
        "",
        &read_back("CANCELED", "0", "BOTH").replace(&format!("{LINK}B"), &entry),
    );
    let leg = h.take("/papi/v1/um/algo/algoOrder");
    assert_eq!(param(&leg.url, "clientAlgoId"), Some(format!("{PM_LINK}s")));
    h.reply(
        leg.id,
        200,
        "",
        &algo_row(301, 's', "STOP_MARKET", true, "BOTH").replace(LINK, PM_LINK),
    );
    let delete = h.take("/papi/v1/um/algo/order");
    assert_eq!(delete.method, Method::Delete);
    assert_eq!(param(&delete.url, "algoId").as_deref(), Some("301"));
    h.reply(delete.id, 200, "", r#"{"complete":true}"#);
    // PM applies the acknowledged cancel about a second later (seen live): the
    // leg still reads NEW, so it is read again after a short wait.
    let early = h.take("/papi/v1/um/algo/algoOrder");
    assert_eq!(param(&early.url, "algoId").as_deref(), Some("301"));
    h.reply(
        early.id,
        200,
        "",
        &format!(r#"{{"algoId":301,"clientAlgoId":"{PM_LINK}s","symbol":"BTCUSDT","algoStatus":"NEW","actualOrderId":"","actualPrice":"0","triggerTime":0}}"#),
    );
    assert!(h.result(9).is_none(), "{:?}", h.result(9));
    assert!(!h.has_request("algoOrder"), "{:?}", h.paths());
    h.advance(500.0);
    h.pm_cancel_proof(301, &format!("{PM_LINK}s"), "BTCUSDT");
    assert!(
        matches!(h.result(9), Some(Ok(_))),
        "{:?} {:?}",
        h.result(9),
        h.failures
    );
}

fn coin_ready() -> Harness {
    let mut h = Harness::started(Options {
        variant: safe_cex_venue_binance::Variant::CoinM,
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    h.respond("/dapi/v1/exchangeInfo", 200, r#"{"symbols":[{"symbol":"BTCUSD_PERP","status":"TRADING","baseAsset":"BTC","quoteAsset":"USD","marginAsset":"BTC","contractType":"PERPETUAL","contractSize":100,"filters":[{"filterType":"PRICE_FILTER","tickSize":"0.1"},{"filterType":"LOT_SIZE","stepSize":"1","minQty":"1","maxQty":"100"},{"filterType":"MARKET_LOT_SIZE","stepSize":"1","minQty":"1","maxQty":"100"}]}]}"#);
    h.respond("/dapi/v2/leverageBracket", 200, "[]");
    h.respond("/dapi/v1/ticker/24hr", 200, r#"[{"symbol":"BTCUSD_PERP","lastPrice":"10000","bidPrice":"9999","askPrice":"10001","priceChangePercent":"0","volume":"1","quoteVolume":"10000","baseVolume":"1"}]"#);
    h.respond(
        "/dapi/v1/ticker/bookTicker",
        200,
        r#"[{"symbol":"BTCUSD_PERP","bidPrice":"9999","askPrice":"10001"}]"#,
    );
    h.respond("/dapi/v1/premiumIndex", 200, r#"[{"symbol":"BTCUSD_PERP","markPrice":"10000","indexPrice":"10000","lastFundingRate":"0","nextFundingTime":100000}]"#);
    h.respond("/dapi/v1/listenKey", 200, r#"{"listenKey":"coin-key"}"#);
    h.respond(
        "/dapi/v1/positionSide/dual",
        200,
        r#"{"dualSidePosition":false}"#,
    );
    h.respond("/dapi/v1/positionRisk", 200, "[]");
    h.respond("/dapi/v1/account", 200, r#"{"assets":[]}"#);
    h.respond("/dapi/v1/openOrders", 200, "[]");
    h.respond("/dapi/v1/openAlgoOrders", 200, "[]");
    let socket = h.socket("/ws/coin-key").unwrap();
    h.event(Event::WsOpened { socket });
    h.answer_open_reads();
    h.requests.clear();
    h
}

#[test]
fn coin_m_links_its_legs_on_the_algo_endpoint() {
    let mut h = coin_ready();
    h.event(Event::Command(Command::PlaceOrders {
        command: 7,
        orders: serde_json::from_str(
            r#"[{"symbol":"BTCUSD_PERP","type":"limit","side":"buy","amount":1,"price":9000,"stopLoss":8000,"takeProfit":11000}]"#,
        )
        .unwrap(),
    }));
    let entry = h.take("/dapi/v1/order");
    let id = param(&entry.url, "newClientOrderId").unwrap();
    assert_eq!(&id[31..], "LK02B", "{id}");
    h.reply(
        entry.id,
        200,
        "",
        r#"{"orderId":101,"symbol":"BTCUSD_PERP","status":"NEW"}"#,
    );
    let sl = h.take("/dapi/v1/algoOrder");
    assert_eq!(
        param(&sl.url, "clientAlgoId"),
        Some(format!("{}s", &id[..35]))
    );
    h.reply(sl.id, 200, "", r#"{"algoId":201}"#);
    let tp = h.take("/dapi/v1/algoOrder");
    assert_eq!(
        param(&tp.url, "clientAlgoId"),
        Some(format!("{}t", &id[..35]))
    );
}

#[test]
fn a_rowless_own_entry_is_read_back_and_its_legs_cancelled() {
    let mut h = ready("plain");
    h.now += SETTLED_MS;
    h.event(Event::Command(Command::CancelOrdersWithSymbols {
        command: 9,
        orders: vec![safe_cex_engine::model::CancelOrderRef {
            id: "31".into(),
            symbol: "BTCUSDT".into(),
        }],
        own_orders: true,
    }));
    let cancel = h.take("/fapi/v1/order");
    assert_eq!(cancel.method, Method::Delete);
    assert_eq!(param(&cancel.url, "orderId").as_deref(), Some("31"));
    h.reply(
        cancel.id,
        200,
        "",
        &cancel_ack("0")
            .replace("\"orderId\":77", "\"orderId\":31")
            .replace("LK02B", "LK02S"),
    );
    // The stand-in carries no client ID: only Binance's row shows the link.
    let read = h.take("/fapi/v1/order");
    assert_eq!(read.method, Method::Get, "{}", read.url);
    assert_eq!(param(&read.url, "orderId").as_deref(), Some("31"));
    h.reply(
        read.id,
        200,
        "",
        &read_back("CANCELED", "0", "BOTH")
            .replace("\"orderId\":77", "\"orderId\":31")
            .replace("LK02B", "LK02S"),
    );
    let sl = take_leg_read(&mut h, 's');
    h.reply(
        sl.id,
        200,
        "",
        &algo_row(201, 's', "STOP_MARKET", true, "BOTH"),
    );
    let leg = take_leg_cancel(&mut h, 201);
    h.reply(
        leg.id,
        200,
        "",
        r#"{"algoId":201,"code":"200","msg":"success"}"#,
    );
    assert!(matches!(h.result(9), Some(Ok(_))), "{:?}", h.failures);
}

#[test]
fn a_pm_leg_still_settling_at_the_command_bound_is_named() {
    let entry = format!("{PM_LINK}S");
    let mut h = pm_ready();
    h.now += SETTLED_MS;
    h.event(Event::Command(Command::CancelOrders {
        command: 9,
        ids: vec![entry.clone()],
    }));
    // Every answer arrives just inside its own 20 s, using up the command's 120 s.
    let slow = |h: &mut Harness, path: &str, body: &str| {
        let request = h.take(path);
        h.now += 19_000.0;
        h.reply(request.id, 200, "", body);
    };
    slow(
        &mut h,
        "/papi/v1/um/order",
        &format!(
            r#"{{"symbol":"BTCUSDT","orderId":77,"clientOrderId":"{entry}","origQty":"0.010","executedQty":"0","status":"CANCELED"}}"#
        ),
    );
    slow(
        &mut h,
        "/papi/v1/um/order",
        &read_back("CANCELED", "0", "BOTH").replace(&format!("{LINK}B"), &entry),
    );
    slow(
        &mut h,
        "/papi/v1/um/algo/algoOrder",
        &algo_row(301, 's', "STOP_MARKET", true, "BOTH").replace(LINK, PM_LINK),
    );
    slow(&mut h, "/papi/v1/um/algo/order", r#"{"complete":true}"#);
    let settling = format!(
        r#"{{"algoId":301,"clientAlgoId":"{PM_LINK}s","symbol":"BTCUSDT","algoStatus":"NEW","actualOrderId":"","actualPrice":"0","triggerTime":0}}"#
    );
    for _ in 0..2 {
        slow(&mut h, "/papi/v1/um/algo/algoOrder", &settling);
        h.advance(500.0);
    }
    let (_, error) = h.failures.last().expect("failed");
    let text = error.legacy_text();
    assert!(text.contains("within the command bound"), "{text}");
    assert!(
        text.contains(&format!(
            "stop-loss leg {PM_LINK}s of cancelled entry {entry}"
        )),
        "{text}"
    );
}

/// A valid private fill frame for entry 77: Binance's own execution evidence.
fn entry_fill_frame(h: &mut Harness, filled: &str) {
    h.message(
        "/private/ws",
        &format!(
            r#"{{"e":"ORDER_TRADE_UPDATE","E":3,"T":3,"o":{{"s":"BTCUSDT","c":"{LINK}B","S":"BUY","o":"LIMIT","f":"GTC","q":"0.010","p":"90","ap":"90","sp":"0","x":"TRADE","X":"PARTIALLY_FILLED","i":77,"l":"{filled}","z":"{filled}","L":"90","T":3,"t":5,"b":"0","a":"0","m":false,"R":false,"wt":"CONTRACT_PRICE","ot":"LIMIT","ps":"BOTH","cp":false,"rp":"0"}}}}"#
        ),
    );
}

/// NX keeps a notice on screen only when it carries one of its listed phrases
/// (`UNMANAGED_ORDER_PHRASES` in tealstreet-next's `unmanagedOrderRisk.ts`).
fn nx_keeps_on_screen(text: &str) -> bool {
    [
        "may still be open",
        "We couldn’t confirm this order. Check Open Orders and Positions before trying again.",
    ]
    .iter()
    .any(|phrase| text.contains(phrase))
}

fn failure_text(h: &Harness, command: u32) -> (String, Option<Outcome>) {
    let (_, error) = h
        .failures
        .iter()
        .rev()
        .find(|(c, _)| *c == command)
        .unwrap_or_else(|| panic!("command {command} failed: {:?}", h.result(command)));
    (error.legacy_text(), error.outcome)
}

#[test]
fn a_fill_in_the_cancel_ack_outranks_a_zero_fill_read_back() {
    let mut h = ready(&format!("{LINK}B"));
    h.now += SETTLED_MS;
    cancel(&mut h, 9);
    let entry = h.take("/fapi/v1/order");
    h.reply(entry.id, 200, "", &cancel_ack("0.004"));
    assert_eq!(h.engine.store().order("77").unwrap().filled, 0.004);
    let read = h.take("/fapi/v1/order");
    h.reply(read.id, 200, "", &read_back("CANCELED", "0", "BOTH"));
    assert!(no_writes(&h), "{:?}", h.paths());
    assert!(!h.has_request("algoOrder"), "{:?}", h.paths());
    let (text, _) = failure_text(&h, 9);
    assert!(
        text.contains("entry 77") && text.contains("stop-loss and take-profit stay open"),
        "{text}"
    );
}

#[test]
fn a_fill_frame_during_a_leg_read_keeps_that_leg() {
    let mut h = ready(&format!("{LINK}B"));
    // A recent entry: the engine still delivers its socket epoch's frames.
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    let sl = take_leg_read(&mut h, 's');
    entry_fill_frame(&mut h, "0.004");
    assert_eq!(h.engine.store().order("77").unwrap().filled, 0.004);
    h.reply(
        sl.id,
        200,
        "",
        &algo_row(201, 's', "STOP_MARKET", true, "BOTH"),
    );
    assert!(no_writes(&h), "{:?}", h.paths());
    assert!(!h.has_request("algoOrder"), "{:?}", h.paths());
    let (text, _) = failure_text(&h, 9);
    assert!(
        text.contains("stop-loss and take-profit stay open"),
        "{text}"
    );
}

#[test]
fn a_fill_after_one_leg_was_cancelled_keeps_the_other_and_names_the_cut_one() {
    let mut h = ready(&format!("{LINK}B"));
    // A recent entry: the engine still delivers its socket epoch's frames.
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    let sl = take_leg_read(&mut h, 's');
    h.reply(
        sl.id,
        200,
        "",
        &algo_row(201, 's', "STOP_MARKET", true, "BOTH"),
    );
    let cancel = take_leg_cancel(&mut h, 201);
    h.reply(
        cancel.id,
        200,
        "",
        r#"{"algoId":201,"code":"200","msg":"success"}"#,
    );
    let tp = take_leg_read(&mut h, 't');
    entry_fill_frame(&mut h, "0.004");
    h.reply(
        tp.id,
        200,
        "",
        &algo_row(202, 't', "TAKE_PROFIT_MARKET", true, "BOTH"),
    );
    assert!(no_writes(&h), "{:?}", h.paths());
    let (text, outcome) = failure_text(&h, 9);
    assert_eq!(outcome, None, "{text}");
    assert!(
        text.contains("its take-profit was kept")
            && text.contains("its stop-loss was already cancelled")
            && text.contains("unprotected")
            && text.contains("Place it again"),
        "{text}"
    );
    assert!(nx_keeps_on_screen(&text), "{text}");
}

#[test]
fn a_fill_during_the_last_leg_cancel_fails_the_command_unprotected() {
    let mut h = ready(&format!("{LINK}B"));
    // A recent entry: the engine still delivers its socket epoch's frames.
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    for (mark, algo, kind) in [('s', 201, "STOP_MARKET"), ('t', 202, "TAKE_PROFIT_MARKET")] {
        let read = take_leg_read(&mut h, mark);
        h.reply(read.id, 200, "", &algo_row(algo, mark, kind, true, "BOTH"));
        let cancel = take_leg_cancel(&mut h, algo);
        if mark == 't' {
            entry_fill_frame(&mut h, "0.004");
        }
        h.reply(
            cancel.id,
            200,
            "",
            &format!(r#"{{"algoId":{algo},"code":"200","msg":"success"}}"#),
        );
    }
    let (text, outcome) = failure_text(&h, 9);
    assert_eq!(outcome, None, "{text}");
    assert!(
        text.contains("its stop-loss and take-profit were already cancelled")
            && text.contains("unprotected")
            && text.contains("Place them again"),
        "{text}"
    );
    // Its only warning is the unprotected one, and no leg may still be open.
    assert!(!text.contains("may still be open"), "{text}");
    assert!(nx_keeps_on_screen(&text), "{text}");
}

#[test]
fn a_nonterminal_read_back_after_an_unknown_order_cancel_keeps_its_fill() {
    let mut h = ready(&format!("{LINK}B"));
    h.now += SETTLED_MS;
    cancel(&mut h, 9);
    let entry = h.take("/fapi/v1/order");
    h.reply(
        entry.id,
        400,
        "",
        r#"{"code":-2011,"msg":"Unknown order sent."}"#,
    );
    let read = h.take("/fapi/v1/order");
    h.reply(
        read.id,
        200,
        "",
        &read_back("PARTIALLY_FILLED", "0.004", "BOTH"),
    );
    assert!(no_writes(&h), "{:?}", h.paths());
    assert!(!h.has_request("algoOrder"), "{:?}", h.paths());
    let (text, _) = failure_text(&h, 9);
    assert!(
        text.contains("entry 77") && text.contains("PARTIALLY_FILLED"),
        "{text}"
    );
    assert!(text.contains("may still be open"), "{text}");
    assert_eq!(h.engine.store().order("77").unwrap().filled, 0.004);
}

#[test]
fn an_unresolved_leg_is_named_as_possibly_open() {
    let mut h = ready(&format!("{LINK}B"));
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    let sl = take_leg_read(&mut h, 's');
    h.reply(
        sl.id,
        200,
        "",
        &algo_row(201, 's', "STOP_MARKET", true, "BOTH").replace("NEW", "TRIGGERING"),
    );
    let tp = take_leg_read(&mut h, 't');
    h.reply(
        tp.id,
        200,
        "",
        &algo_row(202, 't', "TAKE_PROFIT_MARKET", true, "BOTH").replace("NEW", "CANCELED"),
    );
    let (text, outcome) = failure_text(&h, 9);
    assert_eq!(outcome, None, "{text}");
    assert!(
        text.contains("stop-loss of cancelled entry 77") && text.contains("may still be open"),
        "{text}"
    );
    assert!(!text.contains(".."), "{text}");
}

#[test]
fn an_unknown_order_answer_to_an_algo_leg_cancel_is_settled() {
    for code in ["-2011", "-2013"] {
        let mut h = ready(&format!("{LINK}S"));
        h.now += SETTLED_MS;
        cancel(&mut h, 9);
        let entry = h.take("/fapi/v1/order");
        h.reply(
            entry.id,
            200,
            "",
            &cancel_ack("0").replace("LK02B", "LK02S"),
        );
        let read = h.take("/fapi/v1/order");
        h.reply(
            read.id,
            200,
            "",
            &read_back("CANCELED", "0", "BOTH").replace("LK02B", "LK02S"),
        );
        let sl = take_leg_read(&mut h, 's');
        h.reply(
            sl.id,
            200,
            "",
            &algo_row(201, 's', "STOP_MARKET", true, "BOTH"),
        );
        let leg = take_leg_cancel(&mut h, 201);
        h.reply(
            leg.id,
            400,
            "",
            &format!(r#"{{"code":{code},"msg":"Unknown order sent."}}"#),
        );
        assert!(
            matches!(h.result(9), Some(Ok(_))),
            "{code}: {:?}",
            h.failures
        );
    }
}

#[test]
fn enq_real_shaped_algo_ids_use_algo_cancel_and_a_gone_sl_does_not_skip_tp() {
    // Synthetic IDs retain the reported regular-order/algo-ID shapes.
    const ENTRY: &str = "263856879790";
    const SL: u64 = 4_000_002_253_169_995;
    const TP: u64 = SL + 1;
    for code in [-2011, -2013] {
        let entry = entry_row(&format!("{LINK}B"), "0")
            .replace("\"orderId\":77", &format!("\"orderId\":{ENTRY}"));
        let mut h = ready_with_rows(
            false,
            &format!("[{entry}]"),
            &format!(
                "[{},{}]",
                algo_row(SL, 's', "STOP_MARKET", true, "BOTH"),
                algo_row(TP, 't', "TAKE_PROFIT_MARKET", true, "BOTH"),
            ),
        );
        h.now += SETTLED_MS;
        h.event(Event::Command(Command::CancelOrders {
            command: 9,
            ids: vec![ENTRY.into()],
        }));
        let cancel = h.take("/fapi/v1/order");
        assert_eq!(cancel.method, Method::Delete);
        assert_eq!(param(&cancel.url, "orderId").as_deref(), Some(ENTRY));
        h.reply(
            cancel.id,
            200,
            "",
            &cancel_ack("0").replace("\"orderId\":77", &format!("\"orderId\":{ENTRY}")),
        );
        let read = h.take("/fapi/v1/order");
        assert_eq!(read.method, Method::Get);
        h.reply(
            read.id,
            200,
            "",
            &read_back("CANCELED", "0", "BOTH")
                .replace("\"orderId\":77", &format!("\"orderId\":{ENTRY}")),
        );
        let sl = take_leg_read(&mut h, 's');
        h.reply(
            sl.id,
            200,
            "",
            &algo_row(SL, 's', "STOP_MARKET", true, "BOTH"),
        );
        let sl = take_leg_cancel(&mut h, SL);
        h.reply(
            sl.id,
            400,
            "",
            &format!(r#"{{"code":{code},"msg":"Unknown order sent."}}"#),
        );
        let tp = take_leg_read(&mut h, 't');
        h.reply(
            tp.id,
            200,
            "",
            &algo_row(TP, 't', "TAKE_PROFIT_MARKET", true, "BOTH"),
        );
        let tp = take_leg_cancel(&mut h, TP);
        h.reply(tp.id, 200, "", &format!(r#"{{"algoId":{TP},"code":200}}"#));
        assert!(
            matches!(h.result(9), Some(Ok(_))),
            "{code}: {:?}",
            h.failures
        );
        assert!(!h.has_request("/fapi/v1/order"), "{:?}", h.paths());
        for id in [ENTRY.to_owned(), SL.to_string(), TP.to_string()] {
            assert_eq!(
                h.engine.store().order(&id).unwrap().status,
                OrderStatus::Canceled
            );
        }
    }
}

#[test]
fn an_unconfirmed_sl_cancel_still_checks_tp_without_resending_sl() {
    let mut h = ready(&format!("{LINK}B"));
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    let sl = take_leg_read(&mut h, 's');
    h.reply(
        sl.id,
        200,
        "",
        &algo_row(201, 's', "STOP_MARKET", true, "BOTH"),
    );
    let sl = take_leg_cancel(&mut h, 201);
    h.reply(sl.id, 200, "", r#"{"algoId":999,"code":200}"#);
    let tp = take_leg_read(&mut h, 't');
    h.reply(
        tp.id,
        200,
        "",
        &algo_row(202, 't', "TAKE_PROFIT_MARKET", true, "BOTH"),
    );
    let tp = take_leg_cancel(&mut h, 202);
    h.reply(tp.id, 200, "", r#"{"algoId":202,"code":200}"#);
    let (text, outcome) = failure_text(&h, 9);
    assert_eq!(outcome, Some(Outcome::Unknown), "{text}");
    assert!(
        text.contains("stop-loss leg 201") && text.contains("may still be open"),
        "{text}"
    );
    assert!(!text.contains("take-profit"), "{text}");
    assert!(!h.has_request("/fapi/v1/algoOrder"), "{:?}", h.paths());
    assert_eq!(
        h.engine.store().order("77").unwrap().status,
        OrderStatus::Canceled
    );
}

#[test]
fn a_resigned_leg_cancel_that_succeeds_keeps_no_failure_warning() {
    let mut h = ready(&format!("{LINK}B"));
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    let sl = take_leg_read(&mut h, 's');
    h.reply(
        sl.id,
        200,
        "",
        &algo_row(201, 's', "STOP_MARKET", true, "BOTH"),
    );
    let sl = take_leg_cancel(&mut h, 201);
    h.reply(
        sl.id,
        400,
        "",
        r#"{"code":-1022,"msg":"Signature for this request is not valid."}"#,
    );
    let sl = take_leg_cancel(&mut h, 201);
    h.reply(sl.id, 200, "", r#"{"algoId":201,"code":200}"#);
    let tp = take_leg_read(&mut h, 't');
    h.reply(
        tp.id,
        200,
        "",
        &algo_row(202, 't', "TAKE_PROFIT_MARKET", true, "BOTH"),
    );
    let tp = take_leg_cancel(&mut h, 202);
    h.reply(tp.id, 200, "", r#"{"algoId":202,"code":200}"#);
    assert!(matches!(h.result(9), Some(Ok(_))), "{:?}", h.failures);
}

#[test]
fn a_single_conditional_cancel_uses_algo_id() {
    let mut h = ready_with_algos(
        false,
        "plain",
        "0",
        &format!(
            "[{}]",
            algo_row(4_000_002_253_169_995, 's', "STOP_MARKET", true, "BOTH")
        ),
    );
    h.event(Event::Command(Command::CancelOrders {
        command: 9,
        ids: vec!["4000002253169995".into()],
    }));
    assert!(!h.has_request("/fapi/v1/order"), "{:?}", h.paths());
    let cancel = take_leg_cancel(&mut h, 4_000_002_253_169_995);
    h.reply(
        cancel.id,
        200,
        "",
        r#"{"algoId":4000002253169995,"code":"200"}"#,
    );
    assert!(matches!(h.result(9), Some(Ok(_))), "{:?}", h.failures);
}

#[test]
fn symbol_cancel_all_uses_both_regular_and_algo_endpoints() {
    let mut h = ready_with_algos(
        false,
        "plain",
        "0",
        &format!(
            "[{}]",
            algo_row(4_000_002_253_169_995, 's', "STOP_MARKET", true, "BOTH")
        ),
    );
    h.event(Event::Command(Command::CancelSymbolOrders {
        command: 9,
        symbol: "BTCUSDT".into(),
    }));
    for path in ["/fapi/v1/allOpenOrders", "/fapi/v1/algoOpenOrders"] {
        let cancel = h.take(path);
        assert_eq!(cancel.method, Method::Delete);
        assert_eq!(param(&cancel.url, "symbol").as_deref(), Some("BTCUSDT"));
        h.reply(cancel.id, 200, "", r#"{"code":200,"msg":"success"}"#);
    }
    assert!(matches!(h.result(9), Some(Ok(_))), "{:?}", h.failures);
    for id in ["77", "4000002253169995"] {
        assert_eq!(
            h.engine.store().order(id).unwrap().status,
            OrderStatus::Canceled
        );
    }
}

#[test]
fn a_separately_requested_legs_failed_cancel_keeps_its_identity() {
    let leg = algo_row(201, 's', "STOP_MARKET", true, "BOTH");
    let mut h = ready_with_algos(false, &format!("{LINK}S"), "0", &format!("[{leg}]"));
    assert!(h.engine.store().order("201").is_some(), "the leg row");
    h.now += SETTLED_MS;
    h.event(Event::Command(Command::CancelOrders {
        command: 9,
        ids: vec!["77".into(), "201".into()],
    }));
    let entry = h.take("/fapi/v1/order");
    h.reply(
        entry.id,
        200,
        "",
        &cancel_ack("0").replace("LK02B", "LK02S"),
    );
    let leg = take_leg_cancel(&mut h, 201);
    h.reply(
        leg.id,
        400,
        "",
        r#"{"code":-4001,"msg":"Price less than 0."}"#,
    );
    let (text, _) = failure_text(&h, 9);
    assert!(
        text.contains("stop-loss 201") && text.contains("may still be open"),
        "{text}"
    );
}

/// Entry `native` of a ladder: 77 carries `LINK`, every other its own stem.
fn ladder_client(native: u64) -> String {
    if native == 77 {
        format!("{LINK}B")
    } else {
        format!("x-s3vFFRQpAbCdEfGhIjKlMnOpQr{native:03}LK02B")
    }
}

#[test]
fn a_compacted_bulk_cancel_keeps_the_unprotected_warning() {
    // Entry 77's stop-loss is cancelled before its fill arrives; every other
    // entry's read-back is rate limited. Past a dozen entries the detail compacts.
    for count in [2, 20] {
        let natives: Vec<u64> = (77..77 + count).collect();
        let rows: Vec<String> = natives
            .iter()
            .map(|&native| {
                entry_row(&ladder_client(native), "0")
                    .replace(r#""orderId":77"#, &format!(r#""orderId":{native}"#))
            })
            .collect();
        let mut h = ready_with_rows(false, &format!("[{}]", rows.join(",")), "[]");
        h.event(Event::Command(Command::CancelOrders {
            command: 9,
            ids: natives.iter().map(u64::to_string).collect(),
        }));
        while let Some(index) = h.requests.iter().position(|r| {
            ["/fapi/v1/order", "batchOrders", "algoOrder"]
                .iter()
                .any(|p| r.url.contains(p))
        }) {
            let request = h.requests.remove(index);
            let url = request.url.clone();
            if url.contains("batchOrders") {
                let list = urlencoding_decode(&param(&url, "orderIdList").unwrap());
                let acks: Vec<String> = list
                    .trim_matches(|c| c == '[' || c == ']')
                    .split(',')
                    .map(|native| {
                        let native: u64 = native.parse().unwrap();
                        cancel_ack("0")
                            .replace(r#""orderId":77"#, &format!(r#""orderId":{native}"#))
                            .replace(&format!("{LINK}B"), &ladder_client(native))
                    })
                    .collect();
                h.reply(request.id, 200, "", &format!("[{}]", acks.join(",")));
            } else if url.contains("/fapi/v1/order?") && request.method == Method::Delete {
                h.reply(request.id, 200, "", &cancel_ack("0"));
            } else if url.contains("/fapi/v1/order?") {
                if param(&url, "orderId").as_deref() == Some("77") {
                    h.reply(request.id, 200, "", &read_back("CANCELED", "0", "BOTH"));
                } else {
                    h.reply(
                        request.id,
                        429,
                        "",
                        r#"{"code":-1003,"msg":"Too many requests; current limit is 2400 requests per minute."}"#,
                    );
                }
            } else if request.method == Method::Delete {
                assert_eq!(param(&url, "algoId").as_deref(), Some("201"), "{url}");
                h.reply(
                    request.id,
                    200,
                    "",
                    r#"{"algoId":201,"code":"200","msg":"success"}"#,
                );
            } else if param(&url, "clientAlgoId") == Some(format!("{LINK}s")) {
                h.reply(
                    request.id,
                    200,
                    "",
                    &algo_row(201, 's', "STOP_MARKET", true, "BOTH"),
                );
            } else {
                assert_eq!(
                    param(&url, "clientAlgoId"),
                    Some(format!("{LINK}t")),
                    "{url}"
                );
                entry_fill_frame(&mut h, "0.004");
                h.reply(
                    request.id,
                    200,
                    "",
                    &algo_row(202, 't', "TAKE_PROFIT_MARKET", true, "BOTH"),
                );
            }
        }
        let (text, outcome) = failure_text(&h, 9);
        assert_eq!(outcome, None, "{count}: {text}");
        assert!(text.len() <= 4_000, "{count}: {}", text.len());
        assert!(
            text.contains("77") && text.contains("unprotected") && text.contains("again"),
            "{count}: {text}"
        );
        assert!(text.contains("may still be open"), "{count}: {text}");
        // The unprotected warning leads, detailed or compacted, with its own kept phrase.
        assert!(
            text.starts_with(
                "We couldn’t confirm this order. Check Open Orders and Positions before trying again."
            ),
            "{count}: {text}"
        );
    }
}

/// A separate open-orders refresh lists entry 77 partly filled after its
/// cancel already ended it, so the census itself may not replace its row.
fn snapshot_shows_entry_filled(h: &mut Harness) {
    h.event(Event::Command(Command::Venue {
        command: 31,
        action: safe_cex_engine::VenueAction::RefreshOrders { symbols: None },
    }));
    let row = entry_row(&format!("{LINK}B"), "0.004")
        .replace(r#""status":"NEW""#, r#""status":"PARTIALLY_FILLED""#);
    h.respond("/fapi/v1/openOrders", 200, &format!("[{row}]"));
    if h.has_request("/fapi/v1/openAlgoOrders") {
        h.respond("/fapi/v1/openAlgoOrders", 200, "[]");
    }
}

fn no_leg_cancel(h: &Harness) -> bool {
    !h.requests
        .iter()
        .any(|r| r.method == Method::Delete && r.url.contains("/fapi/v1/algoOrder"))
}

#[test]
fn a_snapshot_fill_before_the_first_leg_cancel_keeps_both_legs() {
    let mut h = ready(&format!("{LINK}B"));
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    let sl = take_leg_read(&mut h, 's');
    snapshot_shows_entry_filled(&mut h);
    h.reply(
        sl.id,
        200,
        "",
        &algo_row(201, 's', "STOP_MARKET", true, "BOTH"),
    );
    assert!(no_leg_cancel(&h), "{:?}", h.paths());
    let (text, _) = failure_text(&h, 9);
    assert!(
        text.contains("entry 77") && text.contains("stop-loss and take-profit stay open"),
        "{text}"
    );
}

#[test]
fn a_snapshot_fill_after_one_leg_was_cancelled_keeps_the_other_and_names_the_cut_one() {
    let mut h = ready(&format!("{LINK}B"));
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    let sl = take_leg_read(&mut h, 's');
    h.reply(
        sl.id,
        200,
        "",
        &algo_row(201, 's', "STOP_MARKET", true, "BOTH"),
    );
    let cancel = take_leg_cancel(&mut h, 201);
    h.reply(
        cancel.id,
        200,
        "",
        r#"{"algoId":201,"code":"200","msg":"success"}"#,
    );
    let tp = take_leg_read(&mut h, 't');
    snapshot_shows_entry_filled(&mut h);
    h.reply(
        tp.id,
        200,
        "",
        &algo_row(202, 't', "TAKE_PROFIT_MARKET", true, "BOTH"),
    );
    assert!(no_leg_cancel(&h), "{:?}", h.paths());
    assert_ne!(h.result(9), Some(&Ok("[]".to_owned())));
    let (text, outcome) = failure_text(&h, 9);
    assert_eq!(outcome, None, "{text}");
    assert!(
        text.contains("its take-profit was kept")
            && text.contains("its stop-loss was already cancelled")
            && text.contains("unprotected")
            && text.contains("Place it again"),
        "{text}"
    );
    assert!(nx_keeps_on_screen(&text), "{text}");
}

/// The private stream drops or its listen key expires: fills it would have
/// carried may be lost, so the entry is treated as possibly filled.
fn lapse(h: &mut Harness, expiry: bool) {
    if expiry {
        h.message(
            "/private/ws",
            r#"{"e":"listenKeyExpired","E":3,"listenKey":"pqia91ma19a5s61cv6a81va65sdf19v8a65a1a5s61cv6a81va65sdf19v8a65a1"}"#,
        );
    } else {
        let socket = h.socket("/private/ws").unwrap();
        h.event(Event::WsClosed { socket, code: 1006 });
    }
}

#[test]
fn a_private_stream_lapse_before_the_first_leg_cancel_keeps_both_legs() {
    for expiry in [false, true] {
        let mut h = ready(&format!("{LINK}B"));
        h.now += SETTLED_MS;
        cancel_and_read(&mut h, 9, "CANCELED", "0");
        let sl = take_leg_read(&mut h, 's');
        lapse(&mut h, expiry);
        h.reply(
            sl.id,
            200,
            "",
            &algo_row(201, 's', "STOP_MARKET", true, "BOTH"),
        );
        assert!(no_leg_cancel(&h), "{expiry}: {:?}", h.paths());
        let (text, _) = failure_text(&h, 9);
        assert!(
            text.contains("entry 77")
                && text.contains("may have filled")
                && text.contains("stop-loss and take-profit stay open"),
            "{expiry}: {text}"
        );
        assert!(nx_keeps_on_screen(&text), "{expiry}: {text}");
    }
}

#[test]
fn a_private_stream_lapse_after_a_leg_was_cancelled_names_it_unprotected() {
    for expiry in [false, true] {
        let mut h = ready(&format!("{LINK}B"));
        h.now += SETTLED_MS;
        cancel_and_read(&mut h, 9, "CANCELED", "0");
        let sl = take_leg_read(&mut h, 's');
        h.reply(
            sl.id,
            200,
            "",
            &algo_row(201, 's', "STOP_MARKET", true, "BOTH"),
        );
        let cancel = take_leg_cancel(&mut h, 201);
        h.reply(
            cancel.id,
            200,
            "",
            r#"{"algoId":201,"code":"200","msg":"success"}"#,
        );
        let tp = take_leg_read(&mut h, 't');
        lapse(&mut h, expiry);
        h.reply(
            tp.id,
            200,
            "",
            &algo_row(202, 't', "TAKE_PROFIT_MARKET", true, "BOTH"),
        );
        assert!(no_leg_cancel(&h), "{expiry}: {:?}", h.paths());
        let (text, outcome) = failure_text(&h, 9);
        assert_eq!(outcome, None, "{expiry}: {text}");
        assert!(
            text.contains("may have filled")
                && text.contains("its take-profit was kept")
                && text.contains("its stop-loss was already cancelled")
                && text.contains("unprotected"),
            "{expiry}: {text}"
        );
        assert!(nx_keeps_on_screen(&text), "{expiry}: {text}");
    }
}

#[test]
fn a_private_stream_lapse_during_the_last_leg_cancel_fails_the_command_unprotected() {
    let mut h = ready(&format!("{LINK}B"));
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    for (mark, algo, kind) in [('s', 201, "STOP_MARKET"), ('t', 202, "TAKE_PROFIT_MARKET")] {
        let read = take_leg_read(&mut h, mark);
        h.reply(read.id, 200, "", &algo_row(algo, mark, kind, true, "BOTH"));
        let cancel = take_leg_cancel(&mut h, algo);
        if mark == 't' {
            lapse(&mut h, false);
        }
        h.reply(
            cancel.id,
            200,
            "",
            &format!(r#"{{"algoId":{algo},"code":"200","msg":"success"}}"#),
        );
    }
    let (text, outcome) = failure_text(&h, 9);
    assert_eq!(outcome, None, "{text}");
    assert!(
        text.contains("its stop-loss and take-profit were already cancelled")
            && text.contains("unprotected"),
        "{text}"
    );
}

#[test]
fn an_ambiguous_leg_cancel_answer_is_unknown_and_names_the_leg() {
    for answer in [
        "{}",
        r#"{"algoId":999,"code":"200","msg":"success"}"#,
        r#"{"algoId":201,"msg":"success"}"#,
        r#"{"algoId":201,"code":"oops","msg":"success"}"#,
    ] {
        let mut h = ready(&format!("{LINK}S"));
        h.now += SETTLED_MS;
        cancel(&mut h, 9);
        let entry = h.take("/fapi/v1/order");
        h.reply(
            entry.id,
            200,
            "",
            &cancel_ack("0").replace("LK02B", "LK02S"),
        );
        let read = h.take("/fapi/v1/order");
        h.reply(
            read.id,
            200,
            "",
            &read_back("CANCELED", "0", "BOTH").replace("LK02B", "LK02S"),
        );
        let sl = take_leg_read(&mut h, 's');
        h.reply(
            sl.id,
            200,
            "",
            &algo_row(201, 's', "STOP_MARKET", true, "BOTH"),
        );
        let leg = take_leg_cancel(&mut h, 201);
        h.reply(leg.id, 200, "", answer);
        let (text, outcome) = failure_text(&h, 9);
        assert_eq!(outcome, Some(Outcome::Unknown), "{answer}: {text}");
        assert!(
            text.contains("stop-loss leg 201 of cancelled entry 77")
                && text.contains("may still be open"),
            "{answer}: {text}"
        );
    }
}

#[test]
fn a_cancel_while_the_private_stream_is_down_keeps_the_legs() {
    let mut h = ready(&format!("{LINK}B"));
    h.now += SETTLED_MS;
    lapse(&mut h, false);
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    assert!(!h.has_request("algoOrder"), "{:?}", h.paths());
    let (text, _) = failure_text(&h, 9);
    assert!(
        text.contains("was down")
            && text.contains("may have filled")
            && text.contains("stop-loss and take-profit stay open"),
        "{text}"
    );
    assert!(nx_keeps_on_screen(&text), "{text}");
}

/// Entry 77's private order update, `status`/`execution` with cumulative fill `filled`.
fn entry_frame(status: &str, execution: &str, filled: &str) -> String {
    format!(
        r#"{{"e":"ORDER_TRADE_UPDATE","E":3,"T":3,"o":{{"s":"BTCUSDT","c":"{LINK}B","S":"BUY","o":"LIMIT","f":"GTC","q":"0.010","p":"90","ap":"90","sp":"0","x":"{execution}","X":"{status}","i":77,"l":"{filled}","z":"{filled}","L":"90","T":3,"t":5,"b":"0","a":"0","m":false,"R":false,"wt":"CONTRACT_PRICE","ot":"LIMIT","ps":"BOTH","cp":false,"rp":"0"}}}}"#
    )
}

#[test]
fn a_fill_reported_before_the_cancel_keeps_the_legs_whatever_its_source() {
    for source in ["census", "lookup", "fills", "orders"] {
        // A client-ID lookup reads with the account's read key.
        let mut h = ready_from(
            Options {
                key: Some("api-key".into()),
                secret: Some("secret".into()),
                read_credentials: Some(safe_cex_engine::ReadCredentials {
                    key: "read-key".into(),
                    secret: "read-secret".into(),
                    passphrase: None,
                }),
                ..Options::default()
            },
            false,
            &format!("[{}]", entry_row(&format!("{LINK}B"), "0")),
            "[]",
        );
        let partly = read_back("PARTIALLY_FILLED", "0.004", "BOTH");
        let query = |h: &mut Harness, query| {
            h.event(Event::Command(Command::Query { command: 41, query }));
        };
        match source {
            // The entry's own CANCELED frame ends it, so the census may not replace its row.
            "census" => {
                h.message("/private/ws", &entry_frame("CANCELED", "CANCELED", "0"));
                snapshot_shows_entry_filled(&mut h);
            }
            "lookup" => {
                query(
                    &mut h,
                    safe_cex_engine::Query::OrderByClientId {
                        symbol: "BTCUSDT".into(),
                        client_order_id: format!("{LINK}B"),
                    },
                );
                h.respond("/fapi/v1/order", 200, &partly);
            }
            "fills" => {
                query(
                    &mut h,
                    safe_cex_engine::Query::Fills {
                        symbol: Some("BTCUSDT".into()),
                        order_id: None,
                        from_ms: None,
                        to_ms: None,
                        limit: Some(10),
                    },
                );
                h.respond(
                    "/fapi/v1/userTrades",
                    200,
                    r#"[{"id":1,"symbol":"BTCUSDT","orderId":77,"price":"90","qty":"0.004","side":"BUY","time":2}]"#,
                );
            }
            _ => {
                query(
                    &mut h,
                    safe_cex_engine::Query::OrderHistory {
                        symbol: Some("BTCUSDT".into()),
                        from_ms: None,
                        to_ms: None,
                        limit: Some(10),
                    },
                );
                h.respond("/fapi/v1/allOrders", 200, &format!("[{partly}]"));
            }
        }
        assert!(
            h.result(41).is_none_or(Result::is_ok),
            "{source}: {:?}",
            h.result(41)
        );
        // The control: none of these sources reached the stored row.
        let stored = h.engine.store().order("77").map_or(0.0, |o| o.filled);
        assert_eq!(stored, 0.0, "{source}");
        h.now += SETTLED_MS;
        cancel_and_read(&mut h, 9, "CANCELED", "0");
        assert!(no_leg_cancel(&h), "{source}: {:?}", h.paths());
        let (text, _) = failure_text(&h, 9);
        assert!(
            text.contains("Binance reports a fill for entry 77")
                && text.contains("stop-loss and take-profit stay open"),
            "{source}: {text}"
        );
    }
}

#[test]
fn a_fill_one_cancel_saw_still_fences_the_next_cancel() {
    let mut h = ready(&format!("{LINK}B"));
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    let sl = take_leg_read(&mut h, 's');
    snapshot_shows_entry_filled(&mut h);
    h.reply(
        sl.id,
        200,
        "",
        &algo_row(201, 's', "STOP_MARKET", true, "BOTH"),
    );
    failure_text(&h, 9);
    cancel_and_read(&mut h, 10, "CANCELED", "0");
    assert!(no_leg_cancel(&h), "{:?}", h.paths());
    let (text, _) = failure_text(&h, 10);
    assert!(
        text.contains("Binance reports a fill for entry 77"),
        "{text}"
    );
}

/// SL 201 is cancelled and TP 202's cancel is in flight when `frame` arrives.
fn last_leg_cancel_with_frame(frame: &str) -> Harness {
    let mut h = ready(&format!("{LINK}B"));
    // A recent entry: the engine still delivers its socket epoch's frames.
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    for (mark, algo, kind) in [('s', 201, "STOP_MARKET"), ('t', 202, "TAKE_PROFIT_MARKET")] {
        let read = take_leg_read(&mut h, mark);
        h.reply(read.id, 200, "", &algo_row(algo, mark, kind, true, "BOTH"));
        let cancel = take_leg_cancel(&mut h, algo);
        if mark == 't' {
            h.message("/private/ws", frame);
        }
        h.reply(
            cancel.id,
            200,
            "",
            &format!(r#"{{"algoId":{algo},"code":"200","msg":"success"}}"#),
        );
    }
    h
}

#[test]
fn an_unreadable_order_update_during_the_cascade_is_doubt_not_absence() {
    let fill = entry_frame("PARTIALLY_FILLED", "TRADE", "0.004");
    // Its order and fill figures read, so its fill counts though the update failed to decode.
    for (case, frame) in [
        ("no price", fill.replace(r#""p":"90","#, "")),
        ("no quantity", fill.replace(r#""q":"0.010","#, "")),
    ] {
        let h = last_leg_cancel_with_frame(&frame);
        let (text, outcome) = failure_text(&h, 9);
        assert_eq!(outcome, None, "{case}: {text}");
        assert!(
            text.contains("Entry 77 filled during the cancel")
                && text.contains("its stop-loss and take-profit were already cancelled")
                && text.contains("unprotected"),
            "{case}: {text}"
        );
        assert!(nx_keeps_on_screen(&text), "{case}: {text}");
    }
    let broken = [
        (
            "unreadable cumulative fill",
            fill.replace(r#""z":"0.004""#, r#""z":"x""#),
        ),
        (
            "no order ID",
            fill.replace(r#""i":77,"#, "").replace(r#""p":"90","#, ""),
        ),
        ("unreadable JSON", fill[..fill.len() - 3].to_owned()),
    ];
    for (case, frame) in broken {
        let h = last_leg_cancel_with_frame(&frame);
        let (text, outcome) = failure_text(&h, 9);
        assert_eq!(outcome, None, "{case}: {text}");
        assert!(
            text.contains("couldn’t be read")
                && text.contains("its stop-loss and take-profit were already cancelled")
                && text.contains("unprotected"),
            "{case}: {text}"
        );
        assert!(nx_keeps_on_screen(&text), "{case}: {text}");
    }
    // The control: an unreadable update naming another order is not the entry's.
    let other = fill
        .replace(r#""i":77"#, r#""i":78"#)
        .replace(r#""p":"90","#, "");
    let h = last_leg_cancel_with_frame(&other);
    assert_eq!(h.result(9), Some(&Ok("[]".to_owned())), "{:?}", h.failures);
}

#[test]
fn another_pm_incarnation_of_the_entrys_client_id_is_not_its_fill() {
    let entry = format!("{PM_LINK}S");
    let mut h = pm_ready();
    h.event(Event::Command(Command::CancelOrders {
        command: 9,
        ids: vec![entry.clone()],
    }));
    let cancel = h.take("/papi/v1/um/order");
    h.reply(
        cancel.id,
        200,
        "",
        &format!(r#"{{"symbol":"BTCUSDT","orderId":77,"clientOrderId":"{entry}","origQty":"0.010","executedQty":"0","status":"CANCELED"}}"#),
    );
    let read = h.take("/papi/v1/um/order");
    h.reply(
        read.id,
        200,
        "",
        &read_back("CANCELED", "0", "BOTH").replace(&format!("{LINK}B"), &entry),
    );
    let leg = h.take("/papi/v1/um/algo/algoOrder");
    // Binance order 76 once carried the same client ID; it is not entry 77.
    h.message(
        "/pm/ws",
        &entry_frame("PARTIALLY_FILLED", "TRADE", "0.004")
            .replace(&format!("{LINK}B"), &entry)
            .replace(r#""i":77"#, r#""i":76"#),
    );
    assert_eq!(h.engine.store().order(&entry).unwrap().filled, 0.0);
    h.reply(
        leg.id,
        200,
        "",
        &algo_row(301, 's', "STOP_MARKET", true, "BOTH").replace(LINK, PM_LINK),
    );
    let delete = h.take("/papi/v1/um/algo/order");
    assert_eq!(delete.method, Method::Delete);
    assert_eq!(param(&delete.url, "algoId").as_deref(), Some("301"));
    h.reply(delete.id, 200, "", r#"{"complete":true}"#);
    h.pm_cancel_proof(301, &format!("{PM_LINK}s"), "BTCUSDT");
    assert!(
        matches!(h.result(9), Some(Ok(_))),
        "{:?} {:?}",
        h.result(9),
        h.failures
    );
}

#[test]
fn a_negative_read_back_fill_is_not_proof_of_zero() {
    let mut h = ready(&format!("{LINK}B"));
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "-0.004");
    assert!(!h.has_request("algoOrder"), "{:?}", h.paths());
    let (text, _) = failure_text(&h, 9);
    assert!(
        text.contains("unreadable fill size") && text.contains("may still be open"),
        "{text}"
    );
}

/// A payload-signer engine: private REST only, so no stream can drop.
fn rest_only_ready() -> Harness {
    let mut engine = support::engine(Options {
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    engine
        .set_private_feed_policy(safe_cex_engine::signing_policy::PrivateFeedPolicy::RestOnly)
        .unwrap();
    engine
        .set_public_feed_policy(safe_cex_engine::PublicFeedPolicy::Direct)
        .unwrap();
    let mut h = Harness::from_engine(engine);
    let rows = format!("[{}]", entry_row(&format!("{LINK}B"), "0"));
    while let Some(request) = h.requests.first() {
        let path = request.url.split('?').next().unwrap().to_owned();
        let body = match path.rsplit('/').next().unwrap() {
            "exchangeInfo" => support::EXCHANGE_INFO.to_owned(),
            "leverageBracket" => r#"[{"symbol":"BTCUSDT","brackets":[{"bracket":1,"initialLeverage":125,"notionalCap":50000}]}]"#.to_owned(),
            "24hr" => support::DAILY.to_owned(),
            "bookTicker" => support::BOOK_TICKERS.to_owned(),
            "premiumIndex" => support::PREMIUM.to_owned(),
            "dual" => r#"{"dualSidePosition":false}"#.to_owned(),
            "positionRisk" | "openAlgoOrders" => "[]".to_owned(),
            "symbolConfig" => SYMBOL_CONFIG.to_owned(),
            "account" => ACCOUNT.to_owned(),
            "openOrders" => rows.clone(),
            other => panic!("unexpected REST-only request: {other}"),
        };
        h.respond(&path, 200, &body);
    }
    for path in ["/public/ws", "/market/ws"] {
        if let Some(socket) = h.socket(path) {
            h.event(Event::WsOpened { socket });
        }
    }
    h.answer_open_reads();
    h.requests.clear();
    h
}

#[test]
fn a_rest_only_engine_cascades_on_the_read_back() {
    let mut h = rest_only_ready();
    assert!(h.socket("/private/ws").is_none());
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    for (mark, algo, kind) in [('s', 201, "STOP_MARKET"), ('t', 202, "TAKE_PROFIT_MARKET")] {
        let read = take_leg_read(&mut h, mark);
        h.reply(read.id, 200, "", &algo_row(algo, mark, kind, true, "BOTH"));
        let cancel = take_leg_cancel(&mut h, algo);
        h.reply(
            cancel.id,
            200,
            "",
            &format!(r#"{{"algoId":{algo},"code":"200","msg":"success"}}"#),
        );
    }
    assert_eq!(h.result(9), Some(&Ok("[]".to_owned())), "{:?}", h.failures);
}

/// Fill-history pages for `count` other orders on the entry's symbol, Binance IDs from 1,000.
fn other_orders_fill_history(h: &mut Harness, count: u64) {
    fill_history(h, "/fapi/v1/userTrades", "BTCUSDT", 1_000..1_000 + count);
}

/// Fill-history pages, as NX's historical ingestion reads them, with one
/// filled order per Binance ID in `natives` on `symbol`. These rows carry no
/// client ID.
fn fill_history(h: &mut Harness, path: &str, symbol: &str, natives: std::ops::Range<u64>) {
    let (mut first, end) = (natives.start, natives.end);
    let mut command = 100;
    while first < end {
        let last = (first + 900).min(end);
        let rows: Vec<String> = (first..last)
            .map(|native| {
                format!(r#"{{"id":{native},"symbol":"{symbol}","orderId":{native},"price":"90","qty":"0.001","side":"SELL","time":2}}"#)
            })
            .collect();
        h.event(Event::Command(Command::Query {
            command,
            query: safe_cex_engine::Query::Fills {
                symbol: Some(symbol.into()),
                order_id: None,
                from_ms: None,
                to_ms: None,
                limit: Some(1000),
            },
        }));
        h.respond(path, 200, &format!("[{}]", rows.join(",")));
        assert!(
            h.result(command).is_some_and(Result::is_ok),
            "{:?}",
            h.result(command)
        );
        first = last;
        command += 1;
    }
}

/// Both legs stayed and the command failed with NX's persistent wording.
fn kept_both_legs(h: &Harness, command: u32) -> String {
    assert!(no_leg_cancel(h), "{:?}", h.paths());
    let (text, _) = failure_text(h, command);
    assert!(
        text.contains("stop-loss and take-profit stay open"),
        "{text}"
    );
    text
}

#[test]
fn a_retained_fill_outlives_heavy_fill_history_for_other_orders() {
    let mut h = ready(&format!("{LINK}B"));
    // The census that reports the fill is refused, so only the record holds it.
    h.message("/private/ws", &entry_frame("CANCELED", "CANCELED", "0"));
    snapshot_shows_entry_filled(&mut h);
    assert_eq!(h.engine.store().order("77").map_or(0.0, |o| o.filled), 0.0);
    // Far more other orders than the record keeps: none of them may be an entry.
    other_orders_fill_history(&mut h, 5_000);
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    let text = kept_both_legs(&h, 9);
    assert!(
        text.contains("Binance reports a fill for entry 77"),
        "{text}"
    );
}

/// An open linked entry with Binance ID `native`, its own stem, filled `filled`.
fn linked_row(native: u64, filled: &str) -> String {
    let status = if filled == "0" {
        "NEW"
    } else {
        "PARTIALLY_FILLED"
    };
    entry_row(
        &format!("x-s3vFFRQpAbCdEfGhIjKlMnOp{native:05}LK02B"),
        filled,
    )
    .replace(r#""orderId":77,"#, &format!(r#""orderId":{native},"#))
    .replace(r#""status":"NEW""#, &format!(r#""status":"{status}""#))
}

#[test]
fn a_fill_the_bounded_record_let_go_is_doubt_not_absence() {
    // More held linked entries than the record keeps, each reporting a fill.
    let others = 1_000..1_000 + 4_200;
    let rows = |filled: &str| -> String {
        let rows: Vec<String> = std::iter::once(entry_row(&format!("{LINK}B"), "0"))
            .chain(others.clone().map(|native| linked_row(native, filled)))
            .collect();
        format!("[{}]", rows.join(","))
    };
    let mut h = ready_with_rows(false, &rows("0"), "[]");
    // Entry 77's fill reaches only the record, from a history row with no client ID.
    fill_history(&mut h, "/fapi/v1/userTrades", "BTCUSDT", 77..78);
    h.event(Event::Command(Command::Venue {
        command: 31,
        action: safe_cex_engine::VenueAction::RefreshOrders { symbols: None },
    }));
    h.respond("/fapi/v1/openOrders", 200, &rows("0.001"));
    if h.has_request("/fapi/v1/openAlgoOrders") {
        h.respond("/fapi/v1/openAlgoOrders", 200, "[]");
    }
    assert_eq!(h.engine.store().order("77").map_or(0.0, |o| o.filled), 0.0);
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    let text = kept_both_legs(&h, 9);
    assert!(
        text.contains("no longer holds every report") && nx_keeps_on_screen(&text),
        "{text}"
    );
}

#[test]
fn an_unreadable_history_fill_for_the_entry_is_doubt() {
    for source in ["orders", "fills"] {
        let mut h = ready(&format!("{LINK}B"));
        h.now += SETTLED_MS;
        cancel_and_read(&mut h, 9, "CANCELED", "0");
        let sl = take_leg_read(&mut h, 's');
        let query = match source {
            "orders" => safe_cex_engine::Query::OrderHistory {
                symbol: Some("BTCUSDT".into()),
                from_ms: None,
                to_ms: None,
                limit: Some(10),
            },
            _ => safe_cex_engine::Query::Fills {
                symbol: Some("BTCUSDT".into()),
                order_id: None,
                from_ms: None,
                to_ms: None,
                limit: Some(10),
            },
        };
        h.event(Event::Command(Command::Query { command: 41, query }));
        match source {
            "orders" => h.respond(
                "/fapi/v1/allOrders",
                200,
                &format!("[{}]", read_back("FILLED", "x", "BOTH")),
            ),
            _ => h.respond(
                "/fapi/v1/userTrades",
                200,
                r#"[{"id":1,"symbol":"BTCUSDT","orderId":77,"price":"90","qty":"x","quoteQty":"0.36","side":"BUY","time":2}]"#,
            ),
        }
        h.reply(
            sl.id,
            200,
            "",
            &algo_row(201, 's', "STOP_MARKET", true, "BOTH"),
        );
        let text = kept_both_legs(&h, 9);
        assert!(
            text.contains("couldn’t be read") && nx_keeps_on_screen(&text),
            "{source}: {text}"
        );
    }
}

#[test]
fn a_readable_fill_in_an_update_that_failed_to_decode_outlives_its_command() {
    let mut h = ready(&format!("{LINK}B"));
    // Its price is missing, but its order and fill figures read.
    let frame = entry_frame("PARTIALLY_FILLED", "TRADE", "0.004").replace(r#""p":"90","#, "");
    h.message("/private/ws", &frame);
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    let text = kept_both_legs(&h, 9);
    assert!(
        text.contains("Binance reports a fill for entry 77"),
        "{text}"
    );
    // A later zero-fill read does not erase it.
    cancel_and_read(&mut h, 10, "CANCELED", "0");
    let text = kept_both_legs(&h, 10);
    assert!(
        text.contains("Binance reports a fill for entry 77"),
        "{text}"
    );
}

#[test]
fn a_last_fill_its_cumulative_fill_contradicts_is_doubt() {
    let frame =
        entry_frame("PARTIALLY_FILLED", "TRADE", "0.004").replace(r#""z":"0.004""#, r#""z":"0""#);
    let h = last_leg_cancel_with_frame(&frame);
    let (text, outcome) = failure_text(&h, 9);
    assert_eq!(outcome, None, "{text}");
    assert!(
        text.contains("contradict")
            && text.contains("its stop-loss and take-profit were already cancelled")
            && text.contains("unprotected"),
        "{text}"
    );
    assert!(nx_keeps_on_screen(&text), "{text}");
}

/// Binance's `TRADE_LITE` for one trade of order `native`, client ID `client`.
fn trade_lite(native: u64, client: &str, last: &str) -> String {
    format!(
        r#"{{"e":"TRADE_LITE","E":3,"T":3,"s":"BTCUSDT","q":"0.010","p":"90","m":false,"c":"{client}","S":"BUY","L":"90","l":"{last}","t":5,"i":{native}}}"#
    )
}

#[test]
fn a_trade_lite_fill_before_the_cancel_keeps_the_legs() {
    let mut h = ready(&format!("{LINK}B"));
    h.message("/private/ws", &trade_lite(77, &format!("{LINK}B"), "0.004"));
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    let text = kept_both_legs(&h, 9);
    assert!(
        text.contains("Binance reports a fill for entry 77"),
        "{text}"
    );
}

#[test]
fn realistic_updates_for_the_entry_and_other_orders_leave_a_routine_cascade_as_it_was() {
    let mut h = ready(&format!("{LINK}B"));
    h.message("/private/ws", &entry_frame("NEW", "NEW", "0"));
    // Another order's full fill, under its own Binance ID.
    h.message("/private/ws", &trade_lite(78, "plain-78", "0.004"));
    h.message(
        "/private/ws",
        &entry_frame("PARTIALLY_FILLED", "TRADE", "0.004")
            .replace(r#""i":77"#, r#""i":78"#)
            .replace(&format!("{LINK}B"), "plain-78"),
    );
    other_orders_fill_history(&mut h, 900);
    h.message("/private/ws", &entry_frame("CANCELED", "CANCELED", "0"));
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    for (mark, algo, kind) in [('s', 201, "STOP_MARKET"), ('t', 202, "TAKE_PROFIT_MARKET")] {
        let read = take_leg_read(&mut h, mark);
        h.reply(read.id, 200, "", &algo_row(algo, mark, kind, true, "BOTH"));
        let cancel = take_leg_cancel(&mut h, algo);
        h.reply(
            cancel.id,
            200,
            "",
            &format!(r#"{{"algoId":{algo},"code":"200","msg":"success"}}"#),
        );
    }
    assert_eq!(h.result(9), Some(&Ok("[]".to_owned())), "{:?}", h.failures);
}

/// Both legs read `NEW` and are cancelled, and the command succeeds.
fn cascades_both_legs(h: &mut Harness, command: u32) {
    for (mark, algo, kind) in [('s', 201, "STOP_MARKET"), ('t', 202, "TAKE_PROFIT_MARKET")] {
        let read = take_leg_read(h, mark);
        h.reply(read.id, 200, "", &algo_row(algo, mark, kind, true, "BOTH"));
        let cancel = take_leg_cancel(h, algo);
        h.reply(
            cancel.id,
            200,
            "",
            &format!(r#"{{"algoId":{algo},"code":"200","msg":"success"}}"#),
        );
    }
    assert_eq!(
        h.result(command),
        Some(&Ok("[]".to_owned())),
        "{:?}",
        h.failures
    );
}

#[test]
fn a_history_row_after_an_unreadable_one_still_reports_its_fill() {
    let fill = r#"{"id":2,"symbol":"BTCUSDT","orderId":77,"price":"90","qty":"0.004","side":"BUY","time":2}"#;
    let partly = read_back("PARTIALLY_FILLED", "0.004", "BOTH");
    for (path, bad, good) in [
        // Another order's quantity as a number, then its side missing.
        (
            "/fapi/v1/userTrades",
            r#"{"id":1,"symbol":"BTCUSDT","orderId":78,"price":"90","qty":0.001,"side":"SELL","time":2}"#,
            fill,
        ),
        (
            "/fapi/v1/userTrades",
            r#"{"id":1,"symbol":"BTCUSDT","orderId":78,"price":"90","qty":"0.001","time":2}"#,
            fill,
        ),
        (
            "/fapi/v1/allOrders",
            r#"{"orderId":78,"symbol":"BTCUSDT","executedQty":"0","origQty":"0.010"}"#,
            partly.as_str(),
        ),
    ] {
        let mut h = ready(&format!("{LINK}B"));
        let query = if path.ends_with("allOrders") {
            safe_cex_engine::Query::OrderHistory {
                symbol: Some("BTCUSDT".into()),
                from_ms: None,
                to_ms: None,
                limit: Some(10),
            }
        } else {
            safe_cex_engine::Query::Fills {
                symbol: Some("BTCUSDT".into()),
                order_id: None,
                from_ms: None,
                to_ms: None,
                limit: Some(10),
            }
        };
        h.event(Event::Command(Command::Query { command: 41, query }));
        h.respond(path, 200, &format!("[{bad},{good}]"));
        // The page itself still fails.
        assert!(
            h.result(41).is_some_and(Result::is_err),
            "{bad}: {:?}",
            h.result(41)
        );
        h.now += SETTLED_MS;
        cancel_and_read(&mut h, 9, "CANCELED", "0");
        let text = kept_both_legs(&h, 9);
        assert!(
            text.contains("Binance reports a fill for entry 77"),
            "{bad}: {text}"
        );
    }
}

#[test]
fn a_history_row_naming_no_order_is_doubt_for_its_symbols_entries() {
    // Its own symbol, or the page's when even that can't be read.
    for bad in [
        r#"{"id":1,"symbol":"BTCUSDT","price":"90","qty":"0.004","time":2}"#,
        r#"{"id":1}"#,
        "7",
    ] {
        let mut h = ready(&format!("{LINK}B"));
        h.event(Event::Command(Command::Query {
            command: 41,
            query: safe_cex_engine::Query::Fills {
                symbol: Some("BTCUSDT".into()),
                order_id: None,
                from_ms: None,
                to_ms: None,
                limit: Some(10),
            },
        }));
        h.respond("/fapi/v1/userTrades", 200, &format!("[{bad}]"));
        assert!(h.result(41).is_some_and(Result::is_err), "{bad}");
        h.now += SETTLED_MS;
        cancel_and_read(&mut h, 9, "CANCELED", "0");
        let text = kept_both_legs(&h, 9);
        assert!(
            text.contains("couldn’t be read") && nx_keeps_on_screen(&text),
            "{bad}: {text}"
        );
    }
    // The control: one naming another symbol leaves this entry's cascade as it was.
    let mut h = ready(&format!("{LINK}B"));
    h.event(Event::Command(Command::Query {
        command: 41,
        query: safe_cex_engine::Query::Fills {
            symbol: Some("ETHUSDT".into()),
            order_id: None,
            from_ms: None,
            to_ms: None,
            limit: Some(10),
        },
    }));
    h.respond(
        "/fapi/v1/userTrades",
        200,
        r#"[{"id":1,"symbol":"ETHUSDT","price":"90"}]"#,
    );
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    cascades_both_legs(&mut h, 9);
}

/// NX's historical ingestion on a busy account: `per_symbol` filled orders on
/// each of `symbols` traded symbols, every one newer than entry 77, then
/// `newer_on_entry` more on the entry's own symbol.
fn busy_account(h: &mut Harness, path: &str, symbols: u64, per_symbol: u64, newer_on_entry: u64) {
    let mut next = 1_000;
    for index in 0..symbols {
        let symbol = if index == 0 {
            "BTCUSDT".to_owned()
        } else {
            format!("COIN{index}USDT")
        };
        fill_history(h, path, &symbol, next..next + per_symbol);
        next += per_symbol;
    }
    fill_history(h, path, "BTCUSDT", next..next + newer_on_entry);
}

#[test]
fn an_old_unfilled_entry_cascades_after_heavy_history_on_ten_symbols() {
    let mut h = ready(&format!("{LINK}B"));
    busy_account(&mut h, "/fapi/v1/userTrades", 10, 500, 0);
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    cascades_both_legs(&mut h, 9);
}

#[test]
fn an_old_unfilled_entry_cascades_after_heavy_history_on_forty_symbols() {
    let mut h = ready(&format!("{LINK}B"));
    busy_account(&mut h, "/fapi/v1/userTrades", 40, 150, 120);
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    cascades_both_legs(&mut h, 9);
}

#[test]
fn a_fresh_entry_cascades_after_heavy_history() {
    const FRESH: u64 = 9_000_000;
    let fresh = |text: String| text.replace(r#""orderId":77,"#, &format!(r#""orderId":{FRESH},"#));
    let mut h = ready_with_rows(
        false,
        &format!("[{}]", fresh(entry_row(&format!("{LINK}B"), "0"))),
        "[]",
    );
    busy_account(&mut h, "/fapi/v1/userTrades", 30, 700, 0);
    h.now += SETTLED_MS;
    h.event(Event::Command(Command::CancelOrders {
        command: 9,
        ids: vec![FRESH.to_string()],
    }));
    let entry = h.take("/fapi/v1/order");
    assert_eq!(entry.method, Method::Delete);
    h.reply(entry.id, 200, "", &fresh(cancel_ack("0")));
    let read = h.take("/fapi/v1/order");
    assert_eq!(read.method, Method::Get, "{}", read.url);
    h.reply(read.id, 200, "", &fresh(read_back("CANCELED", "0", "BOTH")));
    cascades_both_legs(&mut h, 9);
}

#[test]
fn a_pm_entry_cascades_after_heavy_history() {
    let mut h = pm_ready();
    busy_account(&mut h, "/papi/v1/um/userTrades", 1, 5_000, 0);
    pm_cancel_cascades_its_leg(&mut h);
}

#[test]
fn independent_cleanup_keeps_both_leg_warnings_at_the_deadline() {
    let mut h = ready(&format!("{LINK}B"));
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    let sl = take_leg_read(&mut h, 's');
    h.reply(
        sl.id,
        200,
        "",
        &algo_row(201, 's', "STOP_MARKET", true, "BOTH"),
    );
    let cancel = take_leg_cancel(&mut h, 201);
    h.reply(cancel.id, 503, "", "Service Unavailable");
    let tp = take_leg_read(&mut h, 't');
    assert!(h.failures.is_empty());
    h.now += 120_000.;
    h.engine.prepare_dispatch(h.now);
    h.collect();
    let (_, error) = h.failures.last().expect("bounded cleanup fails visibly");
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert!(
        error.message.contains("stop-loss leg 201"),
        "{}",
        error.message
    );
    assert!(error.message.contains("take-profit"), "{}", error.message);
    assert!(
        error.message.contains("may still be open"),
        "{}",
        error.message
    );
    let failures = h.failures.len();
    h.reply(
        tp.id,
        200,
        "",
        &algo_row(202, 't', "TAKE_PROFIT_MARKET", true, "BOTH"),
    );
    h.reply(
        cancel.id,
        200,
        "",
        r#"{"algoId":201,"code":"200","msg":"success"}"#,
    );
    assert!(
        no_writes(&h),
        "retired requests must not restart cleanup: {:?}",
        h.paths()
    );
    assert_eq!(h.failures.len(), failures);
}

#[test]
fn independent_cleanup_survives_a_transport_lost_leg_cancel() {
    let mut h = ready(&format!("{LINK}B"));
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    let sl = take_leg_read(&mut h, 's');
    h.reply(
        sl.id,
        200,
        "",
        &algo_row(201, 's', "STOP_MARKET", true, "BOTH"),
    );
    let cancel = take_leg_cancel(&mut h, 201);
    h.event(Event::HttpFailed {
        request: cancel.id,
        error: "connection reset",
    });
    assert!(h.failures.is_empty());
    let tp = take_leg_read(&mut h, 't');
    h.reply(
        tp.id,
        200,
        "",
        &algo_row(202, 't', "TAKE_PROFIT_MARKET", true, "BOTH"),
    );
    let tp_cancel = take_leg_cancel(&mut h, 202);
    h.reply(
        tp_cancel.id,
        200,
        "",
        r#"{"algoId":202,"code":"200","msg":"success"}"#,
    );
    let (_, error) = h.failures.last().expect("original Unknown remains");
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert!(error.message.contains("stop-loss"), "{}", error.message);
    assert!(!error.message.contains("take-profit"), "{}", error.message);
    assert!(no_writes(&h));
}

#[test]
fn independent_pm_take_profit_proof_keeps_its_warning_until_the_answer() {
    for expire in [true, false] {
        let mut h = pm_ready_for_entry("[]", 'B');
        let entry = format!("{PM_LINK}B");
        h.event(Event::Command(Command::CancelOrders {
            command: 9,
            ids: vec![entry.clone()],
        }));
        let cancel = h.take("/papi/v1/um/order");
        h.reply(cancel.id, 200, "", &format!(r#"{{"symbol":"BTCUSDT","orderId":77,"clientOrderId":"{entry}","origQty":"0.010","executedQty":"0","status":"CANCELED"}}"#));
        let read = h.take("/papi/v1/um/order");
        h.reply(
            read.id,
            200,
            "",
            &read_back("CANCELED", "0", "BOTH").replace(&format!("{LINK}B"), &entry),
        );
        for (mark, algo, kind) in [('s', 301, "STOP_MARKET"), ('t', 302, "TAKE_PROFIT_MARKET")] {
            let read = h.take("/papi/v1/um/algo/algoOrder");
            assert_eq!(
                param(&read.url, "clientAlgoId"),
                Some(format!("{PM_LINK}{mark}"))
            );
            h.reply(
                read.id,
                200,
                "",
                &algo_row(algo, mark, kind, true, "BOTH").replace(LINK, PM_LINK),
            );
            let cancel = h.take("/papi/v1/um/algo/order");
            h.reply(
                cancel.id,
                if mark == 's' { 503 } else { 200 },
                "",
                if mark == 's' {
                    "Service Unavailable"
                } else {
                    r#"{"complete":true}"#
                },
            );
            if mark == 's' {
                h.pm_cancel_proof(301, &format!("{PM_LINK}s"), "BTCUSDT");
            }
        }
        let proof = h.take("/papi/v1/um/algo/algoOrder");
        assert_eq!(param(&proof.url, "algoId").as_deref(), Some("302"));
        if expire {
            h.now += 120_000.;
            h.engine.prepare_dispatch(h.now);
            h.collect();
        } else {
            h.reply(proof.id, 200, "", &format!(r#"{{"algoId":302,"clientAlgoId":"{PM_LINK}t","symbol":"BTCUSDT","algoStatus":"NEW","actualOrderId":"","actualPrice":"0","triggerTime":0}}"#));
            h.advance(500.);
            h.pm_cancel_proof(302, &format!("{PM_LINK}t"), "BTCUSDT");
        }
        let (_, error) = h.failures.last().expect("stop-loss stays Unknown");
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        assert!(error.message.contains("stop-loss"), "{}", error.message);
        assert_eq!(
            error.message.contains("take-profit"),
            expire,
            "{}",
            error.message
        );
    }
}

#[test]
fn independent_unknown_keeps_original_unprotected_evidence() {
    let mut h = ready(&format!("{LINK}B"));
    cancel_and_read(&mut h, 9, "CANCELED", "0");
    for (mark, algo, kind) in [('s', 201, "STOP_MARKET"), ('t', 202, "TAKE_PROFIT_MARKET")] {
        let read = take_leg_read(&mut h, mark);
        h.reply(read.id, 200, "", &algo_row(algo, mark, kind, true, "BOTH"));
        let cancel = take_leg_cancel(&mut h, algo);
        if mark == 't' {
            entry_fill_frame(&mut h, "0.004");
            h.reply(cancel.id, 503, "", "Service Unavailable");
        } else {
            h.reply(
                cancel.id,
                200,
                "",
                &format!(r#"{{"algoId":{algo},"code":"200","msg":"success"}}"#),
            );
        }
    }
    let (_, error) = h.failures.last().expect("unconfirmed take-profit");
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    let (_, original_unknown) = error
        .message
        .split_once(safe_cex_engine::UNKNOWN_HTTP_OUTCOME_TEXT)
        .expect("original sealed Unknown retained in the leg failure");
    assert!(
        original_unknown.contains("unprotected") && original_unknown.contains("Place it again"),
        "{original_unknown}"
    );
    assert!(error.message.contains("unprotected"), "{}", error.message);
    assert!(
        error
            .message
            .contains("its stop-loss was already cancelled"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("Place it again"),
        "{}",
        error.message
    );
    assert!(nx_keeps_on_screen(&error.message), "{}", error.message);
}

#[path = "entry_cancel_cascade/cancel_several.rs"]
mod cancel_several;
