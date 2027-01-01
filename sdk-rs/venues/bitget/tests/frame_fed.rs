//! Frame-fed Bitget: the page engine loads only public contracts, opens no
//! socket, takes account state and VENUE_STATE from a data source's frames,
//! and sends each write as its planned requests. Only an order on a coin whose
//! margin mode no frame has named reads it first.
mod support;
use safe_cex_engine::model::PlaceOrderOpts;
use safe_cex_engine::{Command, Event, HttpRequest, Method};
use support::*;

fn page() -> Harness {
    page_with_contracts(CONTRACTS)
}

fn page_with_contracts(contracts: &str) -> Harness {
    let mut h = Harness::started_configure(
        FixtureOptions {
            key: Some("key".into()),
            secret: Some("secret".into()),
            passphrase: Some("pass".into()),
            ..FixtureOptions::default()
        },
        false,
        |engine| engine.set_frame_fed().unwrap(),
    );
    h.respond("/contracts", 200, contracts);
    h
}

#[test]
fn frame_fed_market_close_keeps_its_native_market_cap_after_source_frames() {
    let mut h = page_with_contracts(&CONTRACTS.replace(
        "\"maxOrderQty\":\"120\"",
        "\"maxOrderQty\":\"120\",\"maxMarketOrderQty\":\"40\"",
    ));
    let mut source = Harness::classic();
    let frame = source.engine.snapshot_frame(source.now).to_vec();
    h.engine.apply_frame(h.now, &frame, true).unwrap();
    h.collect();
    let order: PlaceOrderOpts = serde_json::from_str(
        r#"{"symbol":"BTCUSDT","type":"market","side":"sell","amount":100,"reduceOnly":true}"#,
    )
    .unwrap();
    h.command(Command::PlaceOrders {
        command: 11,
        orders: vec![order],
    });
    let request = h.take("/batch-place-order");
    let body: serde_json::Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    let children = body["orderList"].as_array().unwrap();
    let quantities: Vec<f64> = children
        .iter()
        .map(|child| child["size"].as_str().unwrap().parse().unwrap())
        .collect();
    assert_eq!(quantities, vec![26.667, 26.667, 26.666, 20.0]);
    assert!(children.iter().all(|child| child["reduceOnly"] == "YES"));
}

/// A page engine fed a classic data source's snapshot (open order "1").
fn fed() -> Harness {
    let mut source = Harness::classic();
    let frame = source.engine.snapshot_frame(source.now).to_vec();
    let mut h = page();
    h.engine.apply_frame(h.now, &frame, true).unwrap();
    h.collect();
    h
}

/// Fires every timer due in the next ten seconds and returns what was sent.
fn drain(h: &mut Harness) -> Vec<HttpRequest> {
    let until = h.now + 10_000.0;
    loop {
        let mut due: Vec<_> = h
            .timers
            .iter()
            .copied()
            .filter(|(_, at)| *at <= until)
            .collect();
        if due.is_empty() {
            break;
        }
        due.sort_by(|a, b| a.1.total_cmp(&b.1));
        let (timer, at) = due[0];
        h.timers.retain(|(t, _)| *t != timer);
        h.now = h.now.max(at);
        h.event(Event::TimerFired { timer });
    }
    std::mem::take(&mut h.requests)
}

fn place(h: &mut Harness) {
    let order: PlaceOrderOpts = serde_json::from_str(
        r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","price":90,"amount":0.01}"#,
    )
    .unwrap();
    h.command(Command::PlaceOrders {
        command: 7,
        orders: vec![order],
    });
}

#[test]
fn frame_fed_start_reads_only_public_contracts_and_opens_no_socket() {
    let mut h = page();
    assert!(h.sockets.is_empty(), "{:?}", h.sockets);
    assert!(
        h.requests.is_empty(),
        "no tickers, settings or account reads: {:?}",
        h.requests
    );
    assert!(h.engine.store().loaded().markets);
    assert!(drain(&mut h).is_empty(), "no polls");
}

#[test]
fn a_source_snapshot_carries_the_account_type_so_a_placement_is_one_request() {
    let mut h = fed();
    assert!(h.engine.store().order("1").is_some());
    assert!(h.requests.is_empty(), "{:?}", h.requests);
    place(&mut h);
    let sent = std::mem::take(&mut h.requests);
    assert_eq!(sent.len(), 1, "no settings read before the write: {sent:?}");
    assert_eq!(sent[0].method, Method::Post);
    assert!(sent[0].url.contains("/order/"), "{}", sent[0].url);
    h.reply(
        sent[0].id,
        200,
        r#"{"code":"00000","data":{"successList":[{"orderId":"9","clientOid":"c"}],"failureList":[]}}"#,
    );
    assert!(drain(&mut h).is_empty(), "no post-write read or reconnect");
    assert!(h.sockets.is_empty());
}

#[test]
fn a_cancel_of_a_source_order_is_one_request_and_no_read() {
    let mut h = fed();
    h.command(Command::CancelOrders {
        command: 8,
        ids: vec!["1".into()],
    });
    let sent = std::mem::take(&mut h.requests);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].method, Method::Post);
    assert!(sent[0].url.contains("cancel"), "{}", sent[0].url);
    assert!(
        sent[0]
            .body
            .as_deref()
            .unwrap()
            .contains(r#""orderId":"1""#),
        "{:?}",
        sent[0].body
    );
    h.reply(
        sent[0].id,
        200,
        r#"{"code":"00000","data":{"successList":[{"orderId":"1"}],"failureList":[]}}"#,
    );
    assert!(drain(&mut h).is_empty());
}

#[test]
fn an_unknown_placement_outcome_is_never_re_sent_or_read_back() {
    let mut h = fed();
    place(&mut h);
    let sent = std::mem::take(&mut h.requests);
    assert_eq!(sent.len(), 1);
    h.reply(sent[0].id, 502, "bad gateway");
    assert!(drain(&mut h).is_empty(), "no resend and no reconcile read");
}

#[test]
fn writes_wait_for_the_source_account_type() {
    // Before any frame the page engine does not know classic from UTA.
    let mut h = page();
    place(&mut h);
    assert!(h.requests.is_empty(), "{:?}", h.requests);
    let mut source = Harness::classic();
    let frame = source.engine.snapshot_frame(source.now).to_vec();
    h.engine.apply_frame(h.now, &frame, true).unwrap();
    h.collect();
    assert_eq!(h.requests.len(), 1, "{:?}", h.requests);
    assert_eq!(
        h.requests[0].method,
        Method::Post,
        "the frame named the mode"
    );
}

/// A page fed by a classic source with no position, which has not read any coin's setting.
fn fed_without_settings() -> Harness {
    let mut source = Harness::private_started();
    source.respond(
        "/account/settings",
        200,
        r#"{"code":"40084","msg":"Classic Account mode","data":null}"#,
    );
    source.respond("/all-position", 200, r#"{"code":"00000","data":[]}"#);
    source.respond("/account/accounts", 200, ACCOUNT);
    source.orders(OPEN_ORDER);
    source.login();
    let frame = source.engine.snapshot_frame(source.now).to_vec();
    let mut h = page();
    h.engine.apply_frame(h.now, &frame, true).unwrap();
    h.collect();
    assert!(
        h.engine
            .store()
            .setting("BTCUSDT")
            .is_none_or(|s| s.margin_type.is_none())
    );
    h
}

const SETTING: &str = "/mix/account/account?symbol=BTCUSDT";

#[test]
fn an_order_on_an_unread_coin_reads_its_margin_mode_first_and_carries_it() {
    let mut h = fed_without_settings();
    place(&mut h);
    let read = h.take(SETTING);
    assert_eq!(read.method, Method::Get);
    assert!(
        h.requests.is_empty(),
        "nothing is sent yet: {:?}",
        h.requests
    );
    h.reply(
        read.id,
        200,
        r#"{"code":"00000","data":{"posMode":"one_way_mode","marginMode":"isolated","isolatedLongLever":"7","isolatedShortLever":"7"}}"#,
    );
    let sent = std::mem::take(&mut h.requests);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].method, Method::Post);
    let body: serde_json::Value = serde_json::from_str(sent[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["marginMode"], "isolated");
}

#[test]
fn an_order_is_not_sent_when_its_margin_mode_cannot_be_read() {
    let mut h = fed_without_settings();
    place(&mut h);
    let read = h.take(SETTING);
    h.reply(read.id, 200, r#"{"code":"00000","data":{}}"#);
    assert!(h.requests.is_empty(), "{:?}", h.requests);
    let error = h.failures.last().expect("the order is refused");
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
}

/// A UTA data source, as `tests/trading.rs`, with no open orders.
fn uta_source() -> Harness {
    let mut h = Harness::private_started();
    h.respond(
        "/account/settings",
        200,
        r#"{"code":"00000","data":{"holdMode":"hedge_mode"}}"#,
    );
    h.respond(
        "/current-position",
        200,
        &POSITION
            .replace("\"data\":[", "\"data\":{\"list\":[")
            .replace("]}", "]}}"),
    );
    h.respond(
        "/account/assets",
        200,
        r#"{"code":"00000","data":{"accountEquity":"1000","effEquity":"900","unrealisedPnl":"0"}}"#,
    );
    h.respond(
        "/unfilled-orders",
        200,
        r#"{"code":"00000","data":{"list":[]}}"#,
    );
    while h
        .requests
        .iter()
        .any(|r| r.url.contains("/unfilled-strategy-orders"))
    {
        h.respond(
            "/unfilled-strategy-orders",
            200,
            r#"{"code":"00000","data":[]}"#,
        );
    }
    h.login();
    h
}

#[test]
fn a_uta_source_routes_the_page_engines_placement_to_the_uta_api() {
    let mut source = uta_source();
    let frame = source.engine.snapshot_frame(source.now).to_vec();
    let mut h = page();
    h.engine.apply_frame(h.now, &frame, true).unwrap();
    h.collect();
    assert_eq!(
        h.engine.store().hedged(),
        source.engine.store().hedged(),
        "hedge mode arrives as STATUS"
    );
    place(&mut h);
    let sent = std::mem::take(&mut h.requests);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(
        sent[0].url.ends_with("/api/v3/trade/place-order"),
        "{}",
        sent[0].url
    );
    h.reply(
        sent[0].id,
        200,
        r#"{"code":"00000","data":{"orderId":"9","clientOid":"c"}}"#,
    );
    assert!(
        drain(&mut h).is_empty(),
        "UTA's post-write order read is off"
    );
}

/// The writes a command sends, answering each with `body` until none is left.
fn writes(h: &mut Harness, command: Command, body: &str) -> Vec<(Method, String, Option<String>)> {
    h.requests.clear();
    h.command(command);
    let mut sent = Vec::new();
    while let Some(request) = h.requests.iter().position(|r| r.method == Method::Post) {
        let request = h.requests.remove(request);
        sent.push((request.method, request.url.clone(), request.body.clone()));
        h.reply(request.id, 200, body);
    }
    sent
}

#[test]
fn cancel_all_keeps_the_local_request_sequence() {
    let command = || Command::CancelSymbolOrders {
        command: 9,
        symbol: "BTCUSDT".into(),
    };
    let ok = r#"{"code":"00000","data":{"successList":[{"orderId":"1"}],"failureList":[]}}"#;
    let mut local = Harness::classic();
    let local_writes = writes(&mut local, command(), ok);
    let mut h = fed();
    let page_writes = writes(&mut h, command(), ok);
    assert!(!local_writes.is_empty());
    assert_eq!(page_writes, local_writes);
    assert!(drain(&mut h).is_empty(), "and no read on the page engine");
}

#[test]
fn an_amend_without_a_new_id_resolves_it_with_its_own_lookup_as_local() {
    // The ORDER_DETAIL read is part of the amend in LOCAL, so it stays.
    let mut h = fed();
    h.command(Command::AmendOrder {
        command: 10,
        id: "1".into(),
        price: Some(91.0),
        amount: None,
    });
    let modify = h.take("/modify-order");
    assert!(h.requests.is_empty(), "{:?}", h.requests);
    h.reply(modify.id, 200, r#"{"code":"00000","data":{"orderId":"1"}}"#);
    let lookup = h.take("/order/detail");
    assert_eq!(lookup.method, Method::Get);
    h.reply(
        lookup.id,
        200,
        r#"{"code":"00000","data":{"orderId":"2","baseVolume":"0","status":"live"}}"#,
    );
    assert!(
        h.done
            .iter()
            .any(|(id, result)| *id == 10 && result.is_ok()),
        "{:?}",
        h.done
    );
    assert!(drain(&mut h).is_empty(), "nothing after the amend settles");
}

const OK: &str = r#"{"code":"00000","msg":"success","data":{}}"#;

/// The page switches the account to hedge mode against a one-way source.
fn page_switched_to_hedge(source: &mut Harness) -> Harness {
    assert!(
        !source.engine.store().hedged(),
        "the source fixture is one-way"
    );
    let frame = source.engine.snapshot_frame(source.now).to_vec();
    let mut h = page();
    h.engine.apply_frame(h.now, &frame, true).unwrap();
    h.collect();
    h.command(Command::SetPositionMode {
        command: 11,
        hedged: true,
        symbol: None,
    });
    let write = h.take("/set-position-mode");
    assert!(h.requests.is_empty(), "{:?}", h.requests);
    h.reply(write.id, 200, OK);
    assert!(h.engine.store().hedged());
    h
}

fn apply_source(h: &mut Harness, source: &mut Harness) {
    let frame = source.engine.snapshot_frame(source.now).to_vec();
    h.engine.apply_frame(h.now, &frame, true).unwrap();
    h.collect();
}

#[test]
fn a_stale_source_frame_keeps_the_new_mode_and_the_next_order_uses_it() {
    let mut source = Harness::classic();
    let mut h = page_switched_to_hedge(&mut source);
    apply_source(&mut h, &mut source);
    assert!(
        h.engine.store().hedged(),
        "held against the stale one-way frame"
    );
    place(&mut h);
    let sent = std::mem::take(&mut h.requests);
    assert_eq!(sent.len(), 1, "{sent:?}");
    let body = sent[0].body.as_deref().unwrap();
    assert!(
        body.contains(r#""tradeSide":"open""#),
        "a hedge-mode placement: {body}"
    );
}

#[test]
fn a_source_frame_with_the_new_mode_releases_the_hold() {
    let mut source = Harness::classic();
    let mut h = page_switched_to_hedge(&mut source);
    source.engine.store_mut().set_hedged(true);
    apply_source(&mut h, &mut source);
    assert!(h.engine.store().hedged());
    // Released: the source's later one-way mode is taken again.
    source.engine.store_mut().set_hedged(false);
    apply_source(&mut h, &mut source);
    assert!(!h.engine.store().hedged());
}

#[test]
fn refresh_settings_re_reads_the_config_and_writes_nothing() {
    use safe_cex_engine::VenueAction;
    let mut h = Harness::classic();
    h.requests.clear();
    h.command(Command::Venue {
        command: 12,
        action: VenueAction::RefreshSettings {
            symbol: Some("BTCUSDT".into()),
        },
    });
    assert_eq!(h.requests.len(), 1, "{:?}", h.requests);
    assert_eq!(h.requests[0].method, Method::Get);
    assert!(
        h.requests[0]
            .url
            .contains("/mix/account/account?symbol=BTCUSDT"),
        "{}",
        h.requests[0].url
    );
    let read = h.requests.remove(0);
    h.reply(
        read.id,
        200,
        r#"{"code":"00000","data":{"symbol":"btcusdt","marginCoin":"USDT","marginMode":"isolated","posMode":"hedge_mode","isolatedLongLever":"7","isolatedShortLever":"5","crossedMarginLeverage":"3"}}"#,
    );
    assert!(h.engine.store().hedged());
    assert_eq!(
        h.engine.store().setting("BTCUSDT").unwrap().buy_leverage,
        Some(7.0)
    );
    assert!(
        h.requests.iter().all(|r| r.method == Method::Get),
        "{:?}",
        h.requests
    );

    let mut uta = uta_source();
    uta.requests.clear();
    uta.command(Command::Venue {
        command: 13,
        action: VenueAction::RefreshSettings { symbol: None },
    });
    assert_eq!(uta.requests.len(), 1, "{:?}", uta.requests);
    assert_eq!(uta.requests[0].method, Method::Get);
    assert!(
        uta.requests[0].url.ends_with("/account/settings"),
        "{}",
        uta.requests[0].url
    );
}

#[test]
fn a_frame_without_status_or_settings_does_not_release_the_hedge_hold() {
    let mut source = Harness::classic();
    let mut h = page_switched_to_hedge(&mut source);
    // A ticker- or orders-only delta carries no STATUS or SETTINGS: no evidence either way.
    let quiet = safe_cex_engine::wire::FrameWriter::new(Vec::new(), 0.0).finish();
    h.engine.apply_frame(h.now, &quiet, false).unwrap();
    h.collect();
    assert!(h.engine.store().hedged());
    // The source's next, stale one-way frame still cannot undo the write.
    apply_source(&mut h, &mut source);
    assert!(h.engine.store().hedged());
    place(&mut h);
    let sent = std::mem::take(&mut h.requests);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(
        sent[0]
            .body
            .as_deref()
            .unwrap()
            .contains(r#""tradeSide":"open""#)
    );
}

/// Exec sizes a full close by this: true only while the account is known to be unified.
#[test]
fn the_store_says_unified_only_while_the_mode_is_known() {
    let mut source = Harness::classic();
    assert!(!source.engine.store().unified_account());
    source.respond(
        "/account/accounts",
        200,
        r#"{"code":"40085","msg":"Unified Account mode","data":null}"#,
    );
    assert!(!source.engine.store().unified_account(), "not yet read");
    let mut page = page();
    let frame = source.engine.snapshot_frame(source.now).to_vec();
    page.engine.apply_frame(page.now, &frame, true).unwrap();
    assert!(!page.engine.store().unified_account());
    source.respond(
        "/account/settings",
        200,
        r#"{"code":"00000","data":{"holdMode":"hedge_mode"}}"#,
    );
    assert!(source.engine.store().unified_account());
    let frame = source.engine.snapshot_frame(source.now).to_vec();
    page.engine.apply_frame(page.now, &frame, true).unwrap();
    assert!(page.engine.store().unified_account());
}
