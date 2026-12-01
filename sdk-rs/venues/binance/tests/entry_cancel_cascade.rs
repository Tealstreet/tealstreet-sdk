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
    let mut h = Harness::started(Options {
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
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
    let mut row = entry_row(client, filled);
    if hedged {
        row = row.replace(r#""positionSide":"BOTH""#, r#""positionSide":"LONG""#);
    }
    h.respond("/fapi/v1/openOrders", 200, &format!("[{row}]"));
    h.respond("/fapi/v1/openAlgoOrders", 200, "[]");
    for path in ["/public/ws", "/market/ws", "/private/ws"] {
        let socket = h.socket(path).unwrap();
        h.event(Event::WsOpened { socket });
    }
    h.answer_open_position_read();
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
    // The first entry's SL is the first algo write; the second's TP the second.
    assert_eq!(&ids[0][31..], "LK02S", "{ids:?}");
    assert_eq!(&ids[1][31..], "LK03T", "{ids:?}");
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
    h.reply(cancel.id, 200, "", r#"{"algoId":201,"code":"200","msg":"success"}"#);
    let tp = take_leg_read(&mut h, 't');
    h.reply(
        tp.id,
        200,
        "",
        &algo_row(202, 't', "TAKE_PROFIT_MARKET", true, "BOTH"),
    );
    let cancel = take_leg_cancel(&mut h, 202);
    h.reply(cancel.id, 200, "", r#"{"algoId":202,"code":"200","msg":"success"}"#);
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
    h.reply(cancel.id, 200, "", r#"{"algoId":201,"code":"200","msg":"success"}"#);
    assert!(matches!(h.result(9), Some(Ok(_))), "{:?}", h.failures);
    // An SL-only entry names no take-profit, so none is read.
    assert!(no_writes(&h), "{:?}", h.paths());
}

#[test]
fn a_fill_in_the_read_back_keeps_the_legs() {
    let mut h = ready(&format!("{LINK}B"));
    h.now += SETTLED_MS;
    cancel_and_read(&mut h, 9, "CANCELED", "0.004");
    assert!(no_writes(&h), "{:?}", h.paths());
    assert!(matches!(h.result(9), Some(Ok(_))), "{:?}", h.failures);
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
    let (_, error) = h.failures.last().expect("failed");
    let text = error.legacy_text();
    assert!(
        text.contains("stop-loss leg 201 of cancelled entry 77"),
        "{text}"
    );
    // The take-profit was never checked, so it is named too.
    assert!(text.contains("take-profit of cancelled entry 77"), "{text}");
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
        error.legacy_text().contains("stop-loss of cancelled entry 77"),
        "{}",
        error.legacy_text()
    );
}

#[test]
fn an_engine_sealed_leg_cancel_still_names_every_leg() {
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
    let (_, error) = h.failures.last().expect("failed");
    let text = error.legacy_text();
    assert!(text.contains("stop-loss leg 201 of cancelled entry 77"), "{text}");
    assert!(text.contains("take-profit of cancelled entry 77"), "{text}");
    assert_eq!(error.outcome, Some(Outcome::Unknown));
}
