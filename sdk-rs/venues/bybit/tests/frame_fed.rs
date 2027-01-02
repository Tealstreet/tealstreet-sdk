// Rule 5 (Sam, 2026-11-20): display pins move; outcome and no-resend assertions stay.
//! A frame-fed Bybit engine: public instrument metadata only, no sockets, no
//! account reads or polls, and only writes (after markets load) are executed.
mod support;
use safe_cex_engine::Command;
use safe_cex_engine::frame_fed::{DATA_SOURCE_ONLY, MARKETS_NOT_LOADED};
use support::{Harness, Options};

fn frame_fed() -> Harness {
    let mut engine = support::engine(Options {
        key: Some("fixture-public".into()),
        secret: Some("fixture-provider".into()),
        ..Default::default()
    });
    engine.set_frame_fed().unwrap();
    Harness::started_engine(engine)
}

fn load(h: &mut Harness) {
    let paths = h.paths();
    assert!(
        paths
            .iter()
            .all(|path| path.contains("/v5/market/instruments-info")),
        "only public instrument metadata: {paths:?}"
    );
    h.respond("status=PreLaunch", 200, support::PRELAUNCH);
    h.respond("/v5/market/instruments-info", 200, support::INSTRUMENTS);
    assert!(
        h.requests.is_empty(),
        "nothing after metadata: {:?}",
        h.paths()
    );
}

#[test]
fn a_frame_fed_engine_loads_public_metadata_once_and_opens_no_socket() {
    let mut h = frame_fed();
    load(&mut h);
    assert!(h.engine.store().loaded().markets);
    h.advance(120_000.0);
    assert!(h.requests.is_empty(), "no polls: {:?}", h.paths());
    assert!(h.sockets.is_empty(), "no sockets: {:?}", h.sockets);
}

#[test]
fn frame_fed_market_close_splits_with_the_public_market_quantity_cap() {
    let mut h = frame_fed();
    load(&mut h);
    let mut order = support::order();
    order.kind = safe_cex_engine::model::OrderType::Market;
    order.amount = 1100.0;
    order.reduce_only = Some(true);
    h.command(Command::PlaceOrders {
        command: 10,
        orders: vec![order],
    });
    h.respond(
        "/v5/position/list",
        200,
        r#"{"retCode":0,"result":{"list":[{"symbol":"BTCUSDT","positionIdx":0}]}}"#,
    );
    let request = h.take("/v5/order/create-batch");
    let body: serde_json::Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    let children = body["request"].as_array().unwrap();
    let quantities: Vec<f64> = children
        .iter()
        .map(|child| child["qty"].as_str().unwrap().parse().unwrap())
        .collect();
    assert_eq!(quantities, vec![333.334, 333.333, 333.333, 100.0]);
    assert_eq!(
        safe_cex_engine::num::adjust(quantities.iter().sum(), 0.001),
        1100.0
    );
    assert!(children.iter().all(|child| child["reduceOnly"] == true));
}

#[test]
fn writes_before_markets_and_non_writes_are_refused_without_a_request() {
    let mut h = frame_fed();
    h.command(Command::PlaceOrders {
        command: 1,
        orders: vec![support::order()],
    });
    assert!(
        matches!(h.result(1), Some(Err(message)) if message.contains(MARKETS_NOT_LOADED)),
        "{:?}",
        h.result(1)
    );
    load(&mut h);
    h.command(Command::FetchAccount { command: 2 });
    assert!(
        matches!(h.result(2), Some(Err(message)) if message.contains(DATA_SOURCE_ONLY)),
        "{:?}",
        h.result(2)
    );
    assert!(h.requests.is_empty());
}

#[test]
fn a_frame_fed_engine_ingests_frames_and_a_normal_engine_refuses_them() {
    let mut h = frame_fed();
    load(&mut h);
    let frame = h.engine.snapshot_frame(h.now).to_vec();
    assert!(h.engine.apply_frame(h.now, &frame, true).is_ok());
    assert!(h.engine.apply_frame(h.now, b"not a frame", false).is_err());
    let mut normal = Harness::started(Options::default());
    assert!(normal.engine.apply_frame(normal.now, &frame, true).is_err());
    normal.collect();
}

/// A data source's snapshot: one resting order and Bybit's VENUE_STATE
/// (version 1: BTCUSDT linear hedged, no position-bound stops).
fn source_frame() -> Vec<u8> {
    source_frame_at(0.0)
}

/// `source_frame`, written by the source at `written` (the frame header stamp).
fn source_frame_at(written: f64) -> Vec<u8> {
    use safe_cex_engine::model::{Order, OrderSide, OrderStatus, OrderType};
    let mut source = safe_cex_engine::Store::default();
    source.set_orders(vec![Order {
        id: "server-order".into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind: OrderType::Limit,
        side: OrderSide::Sell,
        price: 120.0,
        amount: 0.5,
        filled: 0.0,
        remaining: 0.5,
        reduce_only: false,
        close: None,
        client_order_id: None,
        time_in_force: None,
        last_update: 0.0,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }]);
    let mut state = vec![1u8];
    state.extend_from_slice(&1u32.to_le_bytes());
    state.extend_from_slice(&[0, 1]);
    state.extend_from_slice(&7u16.to_le_bytes());
    state.extend_from_slice(b"BTCUSDT");
    state.extend_from_slice(&0u32.to_le_bytes());
    let mut writer = safe_cex_engine::wire::FrameWriter::new(Vec::new(), written);
    source.write(&source.account_snapshot(), &mut writer);
    writer.venue_state(&state);
    writer.finish()
}

#[test]
fn an_ingested_hedge_mode_places_in_exactly_one_request() {
    let mut h = frame_fed();
    load(&mut h);
    h.engine.apply_frame(h.now, &source_frame(), true).unwrap();
    h.collect();
    h.command(Command::PlaceOrders {
        command: 1,
        orders: vec![support::order()],
    });
    assert_eq!(h.requests.len(), 1, "no mode read: {:?}", h.paths());
    let request = h.take("/v5/order/create");
    let body = request.body.clone().unwrap();
    assert!(
        body.contains(r#""positionIdx":1"#),
        "hedged buy opens long: {body}"
    );
    h.reply(
        request.id,
        200,
        r#"{"retCode":0,"result":{"list":[{"orderId":"o-1"}]},"retExtInfo":{"list":[{"code":0,"msg":"OK"}]}}"#,
    );
    assert!(matches!(h.result(1), Some(Ok(_))), "{:?}", h.result(1));
    h.advance(120_000.0);
    assert!(h.requests.is_empty(), "no follow-up read: {:?}", h.paths());
    assert!(h.sockets.is_empty());
}

#[test]
fn an_ingested_order_cancels_in_exactly_one_request() {
    let mut h = frame_fed();
    load(&mut h);
    h.engine.apply_frame(h.now, &source_frame(), true).unwrap();
    h.collect();
    h.command(Command::CancelOrders {
        command: 1,
        ids: vec!["server-order".into()],
    });
    assert_eq!(h.requests.len(), 1, "{:?}", h.paths());
    let body = h.take("/v5/order/cancel").body.clone().unwrap();
    assert!(
        body.contains("server-order") && body.contains("BTCUSDT"),
        "{body}"
    );
}

fn source_refreshes(h: &Harness) -> Vec<&safe_cex_engine::LogEvent> {
    h.notices
        .iter()
        .filter_map(|notice| match notice {
            safe_cex_engine::Notice::Event(event) if event.code == "orders.refresh" => Some(event),
            _ => None,
        })
        .collect()
}

#[test]
fn an_unknown_plain_cancel_asks_its_source_once_without_a_placement_fence() {
    for level in [safe_cex_engine::Level::Info, safe_cex_engine::Level::Error] {
        let mut h = frame_fed();
        load(&mut h);
        h.engine.set_log_level(level);
        h.engine.apply_frame(h.now, &source_frame(), true).unwrap();
        h.collect();
        h.command(Command::CancelOrders {
            command: 1,
            ids: vec!["server-order".into()],
        });
        let request = h.take("/v5/order/cancel");
        h.event(safe_cex_engine::Event::HttpFailed {
            request: request.id,
            error: "cancel response lost",
        });
        assert_eq!(h.unknown, [1]);
        assert_eq!(
            source_refreshes(&h).len(),
            1,
            "no placement fence is needed"
        );
        assert!(source_refreshes(&h)[0].fields.iter().any(|(key, value)| {
            // Bybit holds no mutation lock scope: conservatively ask for the account.
            *key == "symbols" && matches!(value, safe_cex_engine::Value::Str(s) if s.is_empty())
        }));
        assert_eq!(
            h.engine.store().order("server-order").unwrap().status,
            safe_cex_engine::model::OrderStatus::Open
        );
        h.advance(120_000.);
        assert_eq!(source_refreshes(&h).len(), 1, "no automatic ask loop");
        assert!(h.requests.is_empty(), "no cancel replay or page-side read");
        h.command(Command::PlaceOrders {
            command: 2,
            orders: vec![support::order()],
        });
        assert!(
            h.has_request("/v5/order/create"),
            "plain cancel creates no placement fence"
        );
    }
}

#[test]
fn a_confirmed_or_rejected_cancel_does_not_request_an_unknown_cancel_refresh() {
    for body in [
        r#"{"retCode":0,"result":{},"retExtInfo":{"list":[{"code":0,"msg":"OK"}]}}"#,
        r#"{"retCode":10001,"retMsg":"invalid argument","result":{}}"#,
    ] {
        let mut h = frame_fed();
        load(&mut h);
        h.engine.apply_frame(h.now, &source_frame(), true).unwrap();
        h.collect();
        h.command(Command::CancelOrders {
            command: 1,
            ids: vec!["server-order".into()],
        });
        h.respond("/v5/order/cancel", 200, body);
        assert!(h.unknown.is_empty(), "{body}: {:?}", h.outcomes);
        assert!(source_refreshes(&h).is_empty(), "{body}");
    }
}

#[test]
fn an_unknown_placement_is_never_re_sent() {
    let mut h = frame_fed();
    load(&mut h);
    h.engine.apply_frame(h.now, &source_frame(), true).unwrap();
    h.collect();
    h.command(Command::PlaceOrders {
        command: 1,
        orders: vec![support::order()],
    });
    let request = h.take("/v5/order/create");
    h.event(safe_cex_engine::Event::HttpFailed {
        request: request.id,
        error: "connection reset",
    });
    assert_eq!(h.unknown, vec![1]);
    h.advance(300_000.0);
    assert!(
        h.requests.is_empty(),
        "no reconcile read, no re-send: {:?}",
        h.paths()
    );
}

/// A frame-fed engine with one unknown placement on BTCUSDT, and the source's
/// clock `offset` ms from this host's (as the host measured it).
fn fenced(offset: Option<f64>) -> Harness {
    let mut h = frame_fed();
    load(&mut h);
    h.engine.set_source_clock_offset(offset);
    h.engine.apply_frame(h.now, &source_frame(), true).unwrap();
    h.collect();
    h.command(Command::PlaceOrders {
        command: 1,
        orders: vec![support::order()],
    });
    let request = h.take("/v5/order/create");
    h.event(safe_cex_engine::Event::HttpFailed {
        request: request.id,
        error: "connection reset",
    });
    assert_eq!(h.unknown, vec![1]);
    h
}

/// Ingest a source frame stamped `ahead` ms past this host's now (the
/// source's clock), then try a placement: true when it went out.
fn retry_after(h: &mut Harness, ahead: f64, command: u32) -> bool {
    let stamp = h.now + ahead;
    h.engine
        .apply_frame(h.now, &source_frame_at(stamp), false)
        .unwrap();
    h.collect();
    h.command(Command::PlaceOrders {
        command,
        orders: vec![support::order()],
    });
    let sent = !h.requests.is_empty();
    h.requests.clear();
    sent
}

#[test]
fn a_source_clock_ahead_does_not_lift_a_fence_early() {
    // The server's clock runs 10s ahead; the host measured it.
    let mut h = fenced(Some(10_000.0));
    h.advance(250.0);
    assert!(
        !retry_after(&mut h, 10_000.0, 2),
        "250ms later on one clock"
    );
    h.advance(3_000.0);
    assert!(
        retry_after(&mut h, 10_000.0, 3),
        "past the grace on one clock"
    );
}

#[test]
fn an_unmeasured_source_clock_waits_the_long_grace() {
    let mut h = fenced(None);
    h.advance(3_500.0);
    assert!(
        !retry_after(&mut h, 0.0, 2),
        "3.5s is not enough unmeasured"
    );
    h.advance(27_000.0);
    assert!(retry_after(&mut h, 0.0, 3), "past the unsynced grace");
}

#[test]
fn a_frame_written_right_after_an_unknown_placement_keeps_its_fence() {
    let mut h = frame_fed();
    load(&mut h);
    h.engine.set_source_clock_offset(Some(0.0));
    h.engine.apply_frame(h.now, &source_frame(), true).unwrap();
    h.collect();
    h.command(Command::PlaceOrders {
        command: 1,
        orders: vec![support::order()],
    });
    let request = h.take("/v5/order/create");
    h.event(safe_cex_engine::Event::HttpFailed {
        request: request.id,
        error: "connection reset",
    });
    assert_eq!(h.unknown, vec![1]);
    // The source wrote this before the venue showed the lost order: a retry
    // must not go out, or it could place twice.
    h.advance(250.0);
    h.engine
        .apply_frame(h.now, &source_frame_at(h.now), false)
        .unwrap();
    h.collect();
    h.command(Command::PlaceOrders {
        command: 2,
        orders: vec![support::order()],
    });
    assert!(h.requests.is_empty(), "fenced: {:?}", h.paths());
    assert!(
        matches!(h.result(2), Some(Err(message)) if message.contains("confirm")),
        "{:?}",
        h.result(2)
    );
    // A frame the source wrote well after the loss is the reconcile.
    h.advance(3_000.0);
    h.engine
        .apply_frame(h.now, &source_frame_at(h.now), false)
        .unwrap();
    h.collect();
    h.command(Command::PlaceOrders {
        command: 3,
        orders: vec![support::order()],
    });
    assert_eq!(h.requests.len(), 1, "{:?}", h.paths());
}

/// A data source's snapshot whose STATUS and VENUE_STATE say BTCUSDT is `hedged`.
fn mode_frame(hedged: bool) -> Vec<u8> {
    let mut source = safe_cex_engine::Store::default();
    source.set_hedged(hedged);
    let mut state = vec![1u8];
    state.extend_from_slice(&1u32.to_le_bytes());
    state.extend_from_slice(&[0, u8::from(hedged)]);
    state.extend_from_slice(&7u16.to_le_bytes());
    state.extend_from_slice(b"BTCUSDT");
    state.extend_from_slice(&0u32.to_le_bytes());
    let mut writer = safe_cex_engine::wire::FrameWriter::new(Vec::new(), 0.0);
    source.write(&source.account_snapshot(), &mut writer);
    writer.venue_state(&state);
    writer.finish()
}

fn placed_index(h: &mut Harness, command: u32) -> String {
    h.command(Command::PlaceOrders {
        command,
        orders: vec![support::order()],
    });
    h.await_request("/v5/order/create");
    assert_eq!(h.requests.len(), 1, "{:?}", h.paths());
    let body = h.take("/v5/order/create").body.clone().unwrap();
    let at = body.find(r#""positionIdx":"#).expect("positionIdx") + 14;
    body[at..at + 1].to_owned()
}

/// A one-way account switched to hedge mode on this page engine.
fn switched_to_hedge() -> Harness {
    let mut h = frame_fed();
    load(&mut h);
    h.engine
        .apply_frame(h.now, &mode_frame(false), true)
        .unwrap();
    h.collect();
    h.command(Command::SetPositionMode {
        command: 1,
        hedged: true,
        symbol: None,
    });
    let request = h.take("/v5/position/switch-mode");
    h.reply(
        request.id,
        200,
        r#"{"retCode":0,"retMsg":"OK","result":{},"retExtInfo":{},"time":1672281607343}"#,
    );
    assert!(matches!(h.result(1), Some(Ok(_))), "{:?}", h.result(1));
    assert!(h.requests.is_empty(), "no positions read: {:?}", h.paths());
    h
}

#[test]
fn a_switched_mode_outlasts_a_source_that_has_not_re_read_it() {
    let mut h = switched_to_hedge();
    assert!(h.engine.store().hedged());
    // The source still reports one-way: this engine's confirmed switch stands.
    h.engine
        .apply_frame(h.now, &mode_frame(false), false)
        .unwrap();
    h.collect();
    assert!(h.engine.store().hedged());
    assert_eq!(placed_index(&mut h, 2), "1", "hedged buy opens long");
}

#[test]
fn the_hold_clears_once_the_source_agrees() {
    let mut h = switched_to_hedge();
    h.engine
        .apply_frame(h.now, &mode_frame(true), false)
        .unwrap();
    h.collect();
    // Released: a later source change applies again.
    h.engine
        .apply_frame(h.now, &mode_frame(false), false)
        .unwrap();
    h.collect();
    assert!(!h.engine.store().hedged());
    assert_eq!(placed_index(&mut h, 2), "0");
}

#[test]
fn an_unconfirmed_hold_expires_and_the_source_wins() {
    let mut h = switched_to_hedge();
    h.advance(safe_cex_engine::setting_holds::HOLD_MS);
    h.engine
        .apply_frame(h.now, &mode_frame(false), false)
        .unwrap();
    h.collect();
    assert!(!h.engine.store().hedged());
    assert_eq!(placed_index(&mut h, 2), "0");
}

#[test]
fn a_frame_without_status_does_not_release_the_hedge_hold() {
    let mut h = switched_to_hedge();
    // A ticker- or orders-only delta carries no STATUS: no evidence either way.
    let quiet = safe_cex_engine::wire::FrameWriter::new(Vec::new(), 0.0).finish();
    h.engine.apply_frame(h.now, &quiet, false).unwrap();
    h.collect();
    // The source's next, stale STATUS still cannot put one-way back.
    h.engine
        .apply_frame(h.now, &mode_frame(false), false)
        .unwrap();
    h.collect();
    assert!(h.engine.store().hedged());
    assert_eq!(placed_index(&mut h, 2), "1");
}

/// A one-way BTCUSDT long with a position-bound stop `sl-1`; ETHUSDT is flat
/// and, like BTCUSDT, reported one-way.
fn one_way_position_frame() -> Vec<u8> {
    use safe_cex_engine::model::{
        Order, OrderSide, OrderStatus, OrderType, Position, PositionMode, PositionSide,
    };
    let mut source = safe_cex_engine::Store::default();
    source.set_positions(vec![Position {
        id: "BTCUSDT".into(),
        symbol: "BTCUSDT".into(),
        side: PositionSide::Long,
        entry_price: 100.0,
        notional: 50.0,
        leverage: 10.0,
        margin_type: None,
        position_mode: Some(PositionMode::Oneway),
        unrealized_pnl: 0.0,
        realized_pnl: None,
        contracts: 0.5,
        liquidation_price: 0.0,
        margin_size: None,
        last_update: None,
    }]);
    source.set_orders(vec![Order {
        id: "sl-1".into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind: OrderType::StopLoss,
        side: OrderSide::Sell,
        price: 90.0,
        amount: 0.0,
        filled: 0.0,
        remaining: 0.0,
        reduce_only: true,
        close: None,
        client_order_id: None,
        time_in_force: None,
        last_update: 0.0,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }]);
    let mut state = vec![1u8];
    state.extend_from_slice(&2u32.to_le_bytes());
    for symbol in ["BTCUSDT", "ETHUSDT"] {
        state.extend_from_slice(&[0, 0]);
        state.extend_from_slice(&(symbol.len() as u16).to_le_bytes());
        state.extend_from_slice(symbol.as_bytes());
    }
    state.extend_from_slice(&1u32.to_le_bytes());
    state.extend_from_slice(&4u16.to_le_bytes());
    state.extend_from_slice(b"sl-1");
    let mut writer = safe_cex_engine::wire::FrameWriter::new(Vec::new(), 0.0);
    source.write(&source.account_snapshot(), &mut writer);
    writer.venue_state(&state);
    writer.finish()
}

const PARTIAL_SWITCH: &str = r#"{"retCode":0,"retMsg":"Partial symbols switched successfully, excluding symbols with open orders or positions.","result":{},"retExtInfo":{},"time":1672281607343}"#;

/// TEALSTREET-NEXT-E5Z: a hedge switch Bybit applied everywhere except BTCUSDT.
fn partially_switched_to_hedge() -> Harness {
    let mut h = frame_fed();
    load(&mut h);
    h.engine
        .apply_frame(h.now, &one_way_position_frame(), true)
        .unwrap();
    h.collect();
    h.command(Command::SetPositionMode {
        command: 1,
        hedged: true,
        symbol: None,
    });
    let request = h.take("/v5/position/switch-mode");
    h.reply(request.id, 200, PARTIAL_SWITCH);
    assert!(matches!(h.result(1), Some(Ok(_))), "{:?}", h.result(1));
    h
}

fn placed_index_on(h: &mut Harness, command: u32, symbol: &str) -> String {
    let mut order = support::order();
    order.symbol = symbol.into();
    h.command(Command::PlaceOrders {
        command,
        orders: vec![order],
    });
    h.await_request("/v5/order/create");
    assert_eq!(h.requests.len(), 1, "{:?}", h.paths());
    let body = h.take("/v5/order/create").body.clone().unwrap();
    let at = body.find(r#""positionIdx":"#).expect("positionIdx") + 14;
    body[at..at + 1].to_owned()
}

#[test]
fn a_partial_switch_keeps_the_old_mode_on_a_symbol_with_a_position() {
    let mut h = partially_switched_to_hedge();
    // The source still reports BTCUSDT one-way, which is the truth.
    h.engine
        .apply_frame(h.now, &one_way_position_frame(), false)
        .unwrap();
    h.collect();
    assert_eq!(placed_index_on(&mut h, 2, "BTCUSDT"), "0");
    // A flat symbol did switch, and the source has not re-read it yet.
    assert_eq!(placed_index_on(&mut h, 3, "ETHUSDT"), "1");
}

// TEALSTREET-NEXT-ETK: the stop amend sent positionIdx 1 to a one-way symbol (10001).
#[test]
fn a_stop_amend_after_a_partial_switch_uses_the_symbols_own_mode() {
    let mut h = partially_switched_to_hedge();
    h.command(Command::AmendOrder {
        command: 2,
        id: "sl-1".into(),
        price: Some(95.0),
        amount: None,
    });
    h.await_request("/v5/position/trading-stop");
    let body = h.take("/v5/position/trading-stop").body.clone().unwrap();
    assert!(body.contains(r#""positionIdx":0"#), "{body}");
}

/// TEAL-1409: with another BTCUSDT order unconfirmed, a stop still moves, whole-position
/// or Partial: neither edit cancels it first (TEAL-1562).
#[test]
fn a_held_symbol_still_moves_a_stop() {
    for (amount, path) in [
        (0.0, "/v5/position/trading-stop"),
        (0.01, "/v5/order/amend"),
    ] {
        let mut h = frame_fed();
        load(&mut h);
        h.engine
            .apply_frame(h.now, &one_way_position_frame(), true)
            .unwrap();
        let mut orders = h.engine.store().orders().to_vec();
        orders[0].amount = amount;
        orders[0].remaining = amount;
        orders[0].trigger_type = Some(safe_cex_engine::model::StopTriggerType::MarkPrice);
        h.engine.store_mut().set_orders(orders);
        let store = h.engine.store_mut();
        store.set_tickers(vec![safe_cex_engine::model::Ticker {
            symbol: "BTCUSDT".into(),
            mark: 100.0,
            last: 100.0,
            ..Default::default()
        }]);
        store.observe_ticker_fields("BTCUSDT", (1 << 2) | (1 << 3));
        let now = h.now;
        h.engine
            .hold_orders(now, "BTCUSDT", now, now + 600_000.0, "sl-1");
        h.collect();
        h.command(Command::AmendOrder {
            command: 2,
            id: "sl-1".into(),
            price: Some(95.0),
            amount: None,
        });
        h.await_request(path);
        assert!(h.has_request(path), "{:?}", h.result(2));
    }
}

#[test]
fn an_entrys_stop_scope_decides_which_stops_are_known_apart() {
    for (scope, apart) in [("order", "sl-1"), ("position", "")] {
        let mut h = frame_fed();
        load(&mut h);
        h.engine
            .apply_frame(h.now, &one_way_position_frame(), true)
            .unwrap();
        let entry = serde_json::json!({"symbol":"BTCUSDT","type":"limit","side":"buy",
            "amount":0.01,"price":100,"stopLoss":90,"attachedStopScope":scope});
        h.command(Command::PlaceOrders {
            command: 2,
            orders: vec![serde_json::from_value(entry).unwrap()],
        });
        assert!(h.result(2).is_none(), "{scope}: {:?}", h.result(2));
        assert_eq!(h.engine.stops_apart("BTCUSDT"), apart, "{scope}");
    }
}

#[test]
fn a_partial_switch_names_the_symbols_that_kept_their_mode() {
    let h = partially_switched_to_hedge();
    assert_eq!(
        h.command_errors,
        [(
            1,
            "Hedge mode is on, except for BTCUSDT: Bybit keeps a symbol's position mode while it has open orders or a position. Close them, then switch again.".to_owned()
        )]
    );
}

// Asked again while BTCUSDT still has its position: "not modified" proves nothing about it.
#[test]
fn an_already_set_switch_does_not_claim_a_symbol_with_a_position() {
    let mut h = frame_fed();
    load(&mut h);
    h.engine
        .apply_frame(h.now, &one_way_position_frame(), true)
        .unwrap();
    h.collect();
    h.command(Command::SetPositionMode {
        command: 1,
        hedged: true,
        symbol: None,
    });
    let request = h.take("/v5/position/switch-mode");
    h.reply(
        request.id,
        200,
        r#"{"retCode":110025,"retMsg":"Position mode is not modified","result":{}}"#,
    );
    assert!(matches!(h.result(1), Some(Ok(_))), "{:?}", h.result(1));
    assert_eq!(placed_index_on(&mut h, 2, "BTCUSDT"), "0");
    assert_eq!(placed_index_on(&mut h, 3, "ETHUSDT"), "1");
}

/// A real keyed source: public startup answered, account info loaded.
fn source() -> Harness {
    let mut h = Harness::started(Options {
        key: Some("fixture-public".into()),
        secret: Some("fixture-provider".into()),
        ..Default::default()
    });
    if h.has_request("/v5/account/info") {
        h.respond("/v5/account/info", 200, support::ACCOUNT_INFO);
    }
    if h.has_request("/v5/account/fee-rate") {
        h.respond("/v5/account/fee-rate", 200, support::FEE_RATES);
    }
    h.respond("status=PreLaunch", 200, support::PRELAUNCH);
    h.respond("/v5/market/instruments-info", 200, support::INSTRUMENTS);
    if h.has_request("/v5/market/tickers") {
        h.respond("/v5/market/tickers", 200, support::TICKERS);
    }
    h
}

#[test]
fn a_real_sources_snapshot_carries_its_hedge_mode_to_a_one_request_place() {
    // The source learns BTCUSDT is hedged from its own placement's mode read;
    // its orders reach its store only from its private stream, not modelled here.
    let mut source = source();
    source.requests.clear();
    source.command(Command::PlaceOrders {
        command: 1,
        orders: vec![support::order()],
    });
    source.respond(
        "/v5/position/list",
        200,
        r#"{"retCode":0,"result":{"list":[{"symbol":"BTCUSDT","positionIdx":1},{"symbol":"BTCUSDT","positionIdx":2}]}}"#,
    );
    let create = source.take("/v5/order/create");
    assert!(
        create
            .body
            .as_deref()
            .unwrap()
            .contains(r#""positionIdx":1"#),
        "the source itself places hedged"
    );
    source.reply(
        create.id,
        200,
        r#"{"retCode":0,"result":{"list":[{"orderId":"source-order"}]},"retExtInfo":{"list":[{"code":0,"msg":"OK"}]}}"#,
    );
    let snapshot = source.engine.snapshot_frame(source.now).to_vec();

    let mut h = frame_fed();
    load(&mut h);
    h.engine.apply_frame(h.now, &snapshot, true).unwrap();
    h.collect();
    h.command(Command::PlaceOrders {
        command: 2,
        orders: vec![support::order()],
    });
    assert_eq!(h.requests.len(), 1, "no mode read: {:?}", h.paths());
    let body = h.take("/v5/order/create").body.clone().unwrap();
    assert!(body.contains(r#""positionIdx":1"#), "{body}");
}

/// A data source's frame carrying BTCUSDT's settings row (SETTINGS section).
fn settings_frame(leverage: f64, margin: safe_cex_engine::model::MarginType) -> Vec<u8> {
    let mut source = safe_cex_engine::Store::default();
    source.set_markets(h_markets());
    source.update_setting("BTCUSDT", |s| {
        s.leverage = leverage;
        s.margin_type = Some(margin);
    });
    let mut writer = safe_cex_engine::wire::FrameWriter::new(Vec::new(), 0.0);
    source.write(&source.everything(), &mut writer);
    writer.finish()
}

/// The page engine's own catalogue, so the source's settings rows index the same markets.
fn h_markets() -> Vec<safe_cex_engine::model::Market> {
    let mut h = frame_fed();
    load(&mut h);
    h.engine.store().markets().to_vec()
}

fn loaded_with_settings() -> Harness {
    let mut h = frame_fed();
    load(&mut h);
    let cross = safe_cex_engine::model::MarginType::Cross;
    h.engine
        .apply_frame(h.now, &settings_frame(10.0, cross), true)
        .unwrap();
    h.collect();
    assert_eq!(h.engine.store().setting("BTCUSDT").unwrap().leverage, 10.0);
    h
}

#[test]
fn a_confirmed_leverage_outlasts_a_stale_source_until_it_agrees() {
    use safe_cex_engine::model::MarginType::Cross;
    let mut h = loaded_with_settings();
    h.command(Command::SetLeverage {
        command: 1,
        symbol: "BTCUSDT".into(),
        leverage: 20.0,
        side: None,
    });
    let request = h.take("/v5/position/set-leverage");
    h.reply(
        request.id,
        200,
        r#"{"retCode":0,"retMsg":"OK","result":{},"retExtInfo":{},"time":1672281607343}"#,
    );
    assert!(matches!(h.result(1), Some(Ok(_))), "{:?}", h.result(1));
    assert!(
        h.requests.is_empty(),
        "no read after the write: {:?}",
        h.paths()
    );
    // The source has not re-read: its stale row cannot put 10x back.
    h.engine
        .apply_frame(h.now, &settings_frame(10.0, Cross), false)
        .unwrap();
    h.collect();
    assert_eq!(h.engine.store().setting("BTCUSDT").unwrap().leverage, 20.0);
    // It agrees: released, so its later rows apply again.
    h.engine
        .apply_frame(h.now, &settings_frame(20.0, Cross), false)
        .unwrap();
    h.engine
        .apply_frame(h.now, &settings_frame(10.0, Cross), false)
        .unwrap();
    h.collect();
    assert_eq!(h.engine.store().setting("BTCUSDT").unwrap().leverage, 10.0);
}

#[test]
fn a_confirmed_margin_switch_outlasts_a_stale_source_and_reads_nothing() {
    use safe_cex_engine::model::MarginType::{Cross, Isolated};
    let mut h = loaded_with_settings();
    h.command(Command::SetMarginType {
        command: 1,
        symbol: "BTCUSDT".into(),
        isolated: true,
    });
    let request = h.take("/v5/account/set-margin-mode");
    h.reply(request.id, 200, r#"{"retCode":0,"result":{"reasons":[]}}"#);
    assert!(matches!(h.result(1), Some(Ok(_))), "{:?}", h.result(1));
    assert!(h.requests.is_empty(), "no positions read: {:?}", h.paths());
    let margin = |h: &Harness| h.engine.store().setting("BTCUSDT").unwrap().margin_type;
    assert_eq!(margin(&h), Some(Isolated));
    h.engine
        .apply_frame(h.now, &settings_frame(10.0, Cross), false)
        .unwrap();
    h.collect();
    assert_eq!(margin(&h), Some(Isolated));
    h.engine
        .apply_frame(h.now, &settings_frame(10.0, Isolated), false)
        .unwrap();
    h.engine
        .apply_frame(h.now, &settings_frame(10.0, Cross), false)
        .unwrap();
    h.collect();
    assert_eq!(margin(&h), Some(Cross));
}

#[test]
fn an_already_set_margin_mode_outlasts_an_older_source_frame() {
    use safe_cex_engine::model::MarginType::{Cross, Isolated};
    let mut h = loaded_with_settings();
    h.command(Command::SetMarginType {
        command: 1,
        symbol: "BTCUSDT".into(),
        isolated: true,
    });
    let request = h.take("/v5/account/set-margin-mode");
    h.reply(
        request.id,
        200,
        r#"{"retCode":110026,"retMsg":"not modified","result":{}}"#,
    );
    assert!(matches!(h.result(1), Some(Ok(_))));
    assert!(
        h.requests.is_empty(),
        "a mirror must not issue private reads"
    );
    assert_eq!(
        h.engine.store().setting("BTCUSDT").unwrap().margin_type,
        Some(Isolated)
    );
    h.engine
        .apply_frame(h.now, &settings_frame(10.0, Cross), false)
        .unwrap();
    h.collect();
    assert_eq!(
        h.engine.store().setting("BTCUSDT").unwrap().margin_type,
        Some(Isolated)
    );
}

/// A frame-fed engine opens no feed, but its source streams only the named tickers: an order
/// on any other symbol reads the price first instead of trusting an old frame.
#[test]
fn a_named_ticker_interest_makes_a_frame_fed_engine_read_an_old_price() {
    use safe_cex_engine::ticker_interest::TickerInterest;
    let snapshot = source().engine.snapshot_frame(1_000.0).to_vec();
    for named in [true, false] {
        let mut h = frame_fed();
        if named {
            h.command(Command::SetTickerInterest {
                interest: TickerInterest::Symbols(Vec::new()),
            });
        }
        load(&mut h);
        h.engine.apply_frame(h.now, &snapshot, true).unwrap();
        h.collect();
        h.advance(10_000.0);
        let stored = h.engine.store().ticker("BTCUSDT").unwrap().last;
        let mut order = support::order();
        order.kind = safe_cex_engine::model::OrderType::Conditional;
        order.price = None;
        order.trigger_price = Some(stored + 50.0);
        h.command(Command::PlaceOrders {
            command: 7,
            orders: vec![order],
        });
        h.respond(
            "/v5/position/list",
            200,
            r#"{"retCode":0,"result":{"list":[{"symbol":"BTCUSDT","positionIdx":0}]}}"#,
        );
        let price_read = "/v5/market/tickers?category=linear&symbol=BTCUSDT";
        assert_eq!(h.has_request(price_read), named);
        if named {
            let price = stored + 100.0;
            h.respond(price_read, 200, &format!(
                r#"{{"retCode":0,"result":{{"category":"linear","list":[{{"symbol":"BTCUSDT","lastPrice":"{price}","indexPrice":"{price}","markPrice":"{price}"}}]}}}}"#
            ));
        }
        let body = h.take("/v5/order/create").body.unwrap();
        let direction = if named { 2 } else { 1 };
        let sent = format!("\"triggerDirection\":\"{direction}\"");
        assert!(body.contains(&sent), "{body}");
        assert!(h.sockets.is_empty(), "{:?}", h.sockets);
    }
}

/// The web TWAP preflight asks the page engine, not the worker: its own catalogue read
/// carries `minNotionalValue`, and the source's frames carry the price (TEAL-121).
#[test]
fn a_page_engine_prices_the_minimum_order_value_from_the_source_ticker() {
    use safe_cex_engine::model::{OrderType, Ticker};
    let mut h = frame_fed();
    load(&mut h);
    let mut source = safe_cex_engine::Store::default();
    source.set_tickers(vec![Ticker {
        id: "BTCUSDT".into(),
        symbol: "BTCUSDT".into(),
        last: 100.0,
        ..Ticker::default()
    }]);
    let mut writer = safe_cex_engine::wire::FrameWriter::new(Vec::new(), h.now);
    source.write(&source.everything(), &mut writer);
    let frame = writer.finish();
    h.engine.apply_frame(h.now, &frame, true).unwrap();
    let store = h.engine.store();
    let market = store.market("BTCUSDT").unwrap();
    let price = store.ticker("BTCUSDT").unwrap().last;
    let minimum = h.engine.order_minimum(market, OrderType::Market);
    assert_eq!(
        minimum.required(market, price, false, 2),
        0.0015,
        "$0.15 at 100"
    );
}

const NOT_MODIFIED: &str =
    r#"{"retCode":10001,"retMsg":"order not modified","result":{},"retExtInfo":{}}"#;
const AMENDED: &str =
    r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"parent","orderLinkId":""},"retExtInfo":{}}"#;
const LIVE_STOP: &str = r#""stopLoss":"90","slTriggerBy":"MarkPrice","tpslMode":"Partial""#;
const NO_STOP: &str = r#""stopLoss":"","slTriggerBy":"","tpslMode":"""#;

/// The resting parent as Bybit lists it, `stop` spliced in.
fn parent_row(price: &str, stop: &str) -> String {
    format!(
        r#"{{"category":"linear","symbol":"BTCUSDT","orderId":"parent","orderStatus":"New","orderType":"Limit","side":"Buy","price":"{price}","qty":"1","cumExecQty":"0","leavesQty":"1",{stop}}}"#
    )
}

fn list_orders(h: &mut Harness, row: &str) {
    while h.has_request("/v5/order/realtime") {
        let request = h.take("/v5/order/realtime");
        let list = if request.url.contains("settleCoin=USDT") {
            row
        } else {
            ""
        };
        h.reply(
            request.id,
            200,
            &format!(r#"{{"retCode":0,"result":{{"list":[{list}],"nextPageCursor":""}}}}"#),
        );
    }
}

fn feed(source: &mut Harness, page: &mut Harness) {
    let frame = source.engine.snapshot_frame(source.now).to_vec();
    page.engine.apply_frame(page.now, &frame, true).unwrap();
    page.collect();
}

/// The frame a running source sends between snapshots: only what changed since the last.
fn feed_changes(source: &mut Harness, page: &mut Harness) {
    let frame = source.engine.take_frame(source.now).map(<[u8]>::to_vec);
    if let Some(frame) = frame {
        page.engine.apply_frame(page.now, &frame, false).unwrap();
        page.collect();
    }
}

type Feed = fn(&mut Harness, &mut Harness);
const FEEDS: [Feed; 2] = [feed, feed_changes];

/// Answers the one read a "not modified" clear makes: its parent, by id.
fn answer_parent_read(page: &mut Harness, row: &str) {
    let request = page.take("/v5/order/realtime");
    assert!(request.url.contains("orderId=parent"), "{}", request.url);
    page.reply(
        request.id,
        200,
        &format!(
            r#"{{"retCode":0,"result":{{"category":"linear","list":[{row}],"nextPageCursor":""}}}}"#
        ),
    );
    page.advance(0.0);
}

/// The command ended Unknown, never done, in words the UI keeps on screen.
fn unknown(page: &Harness, command: u32) -> String {
    assert!(
        page.unknown.contains(&command),
        "{:?}",
        page.result(command)
    );
    let Some(Err(message)) = page.result(command) else {
        panic!("{:?}", page.result(command));
    };
    assert!(message.contains("may still be open"), "{message}");
    message.clone()
}

/// Every orders read the page asked for, answered by the source as its host does.
fn relay_asks(source: &mut Harness, page: &mut Harness, row: &str) -> usize {
    let asks = source_refreshes(page).len();
    page.notices.clear();
    for ask in 0..asks {
        source.command(Command::Venue {
            command: 900 + ask as u32,
            action: safe_cex_engine::VenueAction::RefreshOrders { symbols: None },
        });
        source.advance(1.0);
        list_orders(source, row);
    }
    asks
}

/// A LOCAL account: the source lists `parent` with a live attached stop, the page shows it.
fn page_with_attached_stop() -> (Harness, Harness) {
    let mut source = source();
    list_orders(&mut source, &parent_row("100", LIVE_STOP));
    let mut page = frame_fed();
    load(&mut page);
    feed(&mut source, &mut page);
    assert!(shows_stop(&page));
    page.notices.clear();
    (source, page)
}

fn shows_stop(h: &Harness) -> bool {
    h.engine.store().order("parent__stop_loss").is_some()
}

fn cancel_stop(page: &mut Harness, command: u32, answer: &str) {
    page.command(Command::CancelOrders {
        command,
        ids: vec!["parent__stop_loss".into()],
    });
    let request = page.take("/v5/order/amend");
    assert!(
        request
            .body
            .as_deref()
            .unwrap()
            .contains(r#""stopLoss":"0""#)
    );
    page.reply(request.id, 200, answer);
}

/// TEAL-1054: the source owns the rows and no frame of its own removes a cleared leg, so
/// a page that reads for itself sees the stop return with the source's next frame.
#[test]
fn a_cancelled_attached_stop_leaves_the_source_and_a_parent_amend_cannot_restore_it() {
    for feed in FEEDS {
        let (mut source, mut page) = page_with_attached_stop();
        cancel_stop(&mut page, 1, AMENDED);
        assert!(matches!(page.result(1), Some(Ok(_))));
        page.advance(250.0);
        assert!(page.requests.is_empty(), "{:?}", page.paths());
        assert_eq!(
            relay_asks(&mut source, &mut page, &parent_row("100", NO_STOP)),
            1
        );
        feed(&mut source, &mut page);
        assert!(!shows_stop(&source) && !shows_stop(&page));

        // The amended parent's own frame re-sends the source's rows: the stop is not among them.
        let socket = source.socket("/v5/private").unwrap();
        source.event(safe_cex_engine::Event::WsOpened { socket });
        source.message("/v5/private", r#"{"success":true,"op":"auth"}"#);
        source.message(
            "/v5/private",
            &format!(
                r#"{{"topic":"order","data":[{}]}}"#,
                parent_row("101", NO_STOP)
            ),
        );
        feed(&mut source, &mut page);
        assert_eq!(page.engine.store().order("parent").unwrap().price, 101.0);
        assert!(!shows_stop(&page));
    }
}

/// Bybit answers a clear of a stop it no longer holds "order not modified": the cancel is
/// done once a read of the parent shows no stop, and the source's own read removes the row.
#[test]
fn a_stop_bybit_no_longer_has_cancels_once_its_parent_shows_none() {
    for feed in FEEDS {
        let (mut source, mut page) = page_with_attached_stop();
        cancel_stop(&mut page, 1, NOT_MODIFIED);
        assert!(page.result(1).is_none(), "{:?}", page.result(1));
        answer_parent_read(&mut page, &parent_row("100", NO_STOP));
        assert!(
            matches!(page.result(1), Some(Ok(_))),
            "{:?}",
            page.result(1)
        );
        assert!(shows_stop(&page), "the page removes no source row itself");
        page.advance(250.0);
        assert!(page.requests.is_empty(), "{:?}", page.paths());
        assert_eq!(
            relay_asks(&mut source, &mut page, &parent_row("100", NO_STOP)),
            1
        );
        feed(&mut source, &mut page);
        assert!(!shows_stop(&source) && !shows_stop(&page));
    }
}

#[test]
fn a_stop_its_parent_still_shows_is_unknown_and_stays_after_an_order_not_modified() {
    for feed in FEEDS {
        let (mut source, mut page) = page_with_attached_stop();
        cancel_stop(&mut page, 1, NOT_MODIFIED);
        answer_parent_read(&mut page, &parent_row("100", LIVE_STOP));
        let error = unknown(&page, 1);
        assert!(error.contains("still shows the stop loss"));
        for wait in [250.0, 1_750.0] {
            page.advance(wait);
            assert!(relay_asks(&mut source, &mut page, &parent_row("100", LIVE_STOP)) >= 1);
            feed(&mut source, &mut page);
            assert!(shows_stop(&source) && shows_stop(&page));
        }
    }
}

/// Nothing short of the open parent's own row without the stop proves the cancel.
#[test]
fn an_order_not_modified_no_read_confirms_is_unknown() {
    let row =
        |row: String| format!(r#"{{"retCode":0,"result":{{"category":"linear","list":[{row}]}}}}"#);
    let parent = parent_row("100", NO_STOP);
    for (status, body) in [
        (200, row(String::new())),
        (200, row(parent.replace("\"New\"", "\"Filled\""))),
        (200, row(parent.replace("\"New\"", "\"Cancelled\""))),
        (200, row(parent.replace("\"parent\"", "\"other\""))),
        (200, row(parent.replace("BTCUSDT", "ETHUSDT"))),
        (200, row(parent.replace("\"stopLoss\":\"\",", ""))),
        (200, row(format!("{parent},{parent}"))),
        (
            200,
            r#"{"retCode":10006,"retMsg":"Too many visits!","result":{}}"#.into(),
        ),
        (500, row(parent.clone())),
        (200, "not json".into()),
    ] {
        let (_, mut page) = page_with_attached_stop();
        cancel_stop(&mut page, 1, NOT_MODIFIED);
        page.respond("/v5/order/realtime", status, &body);
        page.advance(0.0);
        let error = unknown(&page, 1);
        assert!(error.contains("didn’t confirm"), "{body}: {error:?}");
        assert!(shows_stop(&page));
    }
    let (_, mut page) = page_with_attached_stop();
    cancel_stop(&mut page, 1, NOT_MODIFIED);
    let request = page.take("/v5/order/realtime").id;
    page.event(safe_cex_engine::Event::HttpFailed {
        request,
        error: "connection lost",
    });
    page.advance(0.0);
    unknown(&page, 1);
}

/// Each leg is read for itself: one proved gone never vouches for the other.
#[test]
fn two_unmodified_clears_settle_on_both_reads() {
    const BOTH: &str = r#""stopLoss":"90","takeProfit":"120","tpslMode":"Partial""#;
    for (left, done) in [
        (r#""stopLoss":"","takeProfit":"""#, true),
        (r#""stopLoss":"","takeProfit":"120""#, false),
    ] {
        let mut source = source();
        list_orders(&mut source, &parent_row("100", BOTH));
        let mut page = frame_fed();
        load(&mut page);
        feed(&mut source, &mut page);
        page.command(Command::CancelOrders {
            command: 1,
            ids: vec!["parent__stop_loss".into(), "parent__take_profit".into()],
        });
        page.respond("/v5/order/amend", 200, NOT_MODIFIED);
        page.respond("/v5/order/amend", 200, NOT_MODIFIED);
        answer_parent_read(&mut page, &parent_row("100", left));
        assert!(page.result(1).is_none(), "one read is still out");
        answer_parent_read(&mut page, &parent_row("100", left));
        if done {
            assert!(matches!(page.result(1), Some(Ok(_))));
        } else {
            assert!(unknown(&page, 1).contains("take profit"));
        }
    }
}

/// Only Bybit's exact, clean answer settles a clear; anything else stays an error.
#[test]
fn an_unproven_clear_refusal_is_still_reported() {
    for (status, answer) in [
        (
            200,
            r#"{"retCode":10001,"retMsg":"params error","result":{},"retExtInfo":{}}"#,
        ),
        (
            200,
            r#"{"retCode":10001,"retMsg":"order not modified","result":{"orderId":"foreign"},"retExtInfo":{}}"#,
        ),
        (500, NOT_MODIFIED),
    ] {
        let (_, mut page) = page_with_attached_stop();
        page.command(Command::CancelOrders {
            command: 1,
            ids: vec!["parent__stop_loss".into()],
        });
        page.respond("/v5/order/amend", status, answer);
        assert!(
            matches!(page.result(1), Some(Err(_))),
            "{status} {answer}: {:?}",
            page.result(1)
        );
        assert!(shows_stop(&page));
    }
}

/// The parent is gone, so the leg's fate is unknown: the refusal stands, and a read decides.
#[test]
fn clearing_a_leg_whose_parent_is_gone_asks_for_a_read_without_hiding_it() {
    let (_, mut page) = page_with_attached_stop();
    cancel_stop(
        &mut page,
        1,
        r#"{"retCode":110001,"retMsg":"order not exists or too late to replace","result":{},"retExtInfo":{}}"#,
    );
    assert!(shows_stop(&page));
    page.advance(250.0);
    assert_eq!(source_refreshes(&page).len(), 1);
}

const HYRO_POSITIONS: &str =
    r#"{"retCode":0,"result":{"category":"linear","list":[],"nextPageCursor":""}}"#;
const HYRO_WALLET: &str = r#"{"retCode":0,"result":{"list":[{"accountType":"UNIFIED","totalEquity":"1000","totalAvailableBalance":"900","coin":[{"coin":"USDT","equity":"1000","walletBalance":"1000"}]}]}}"#;

fn hyro_options() -> Options {
    Options {
        key: Some("fixture-public".into()),
        secret: Some("fixture-provider".into()),
        variant: safe_cex_venue_bybit::Variant::Hyrotrader,
        endpoints: Some(safe_cex_venue_bybit::Endpoints {
            rest: "https://hyro.example".into(),
            public_ws: "wss://hyro.example/v5/public/linear".into(),
            private_ws: "wss://hyro.example/v5/private".into(),
        }),
        ..Default::default()
    }
}

fn answer_hyro_snapshot(h: &mut Harness, row: &str) {
    list_orders(h, row);
    h.respond("/v5/position/list", 200, HYRO_POSITIONS);
    h.respond("/v5/account/wallet-balance", 200, HYRO_WALLET);
}

/// A HyroTrader source past its handshake, `parent` listed with a live attached stop.
fn hyro_source() -> Harness {
    let mut h = Harness::started(hyro_options());
    if h.has_request("/v5/account/fee-rate") {
        h.respond("/v5/account/fee-rate", 200, support::FEE_RATES);
    }
    if h.has_request("status=PreLaunch") {
        h.respond("status=PreLaunch", 200, support::PRELAUNCH);
    }
    h.respond("/v5/market/instruments-info", 200, support::INSTRUMENTS);
    if h.has_request("/v5/market/tickers") {
        h.respond("/v5/market/tickers", 200, support::TICKERS);
    }
    let socket = h.socket("/v5/private").unwrap();
    h.event(safe_cex_engine::Event::WsOpened { socket });
    for op in ["auth", "subscribe"] {
        let sent = h.sent_on("/v5/private");
        let text = sent.iter().rev().find(|t| t.contains(op)).unwrap();
        let sent: serde_json::Value = serde_json::from_str(text).unwrap();
        let ack = serde_json::json!({"op": op, "req_id": sent["req_id"], "success": true});
        h.message("/v5/private", &ack.to_string());
    }
    answer_hyro_snapshot(&mut h, &parent_row("100", LIVE_STOP));
    assert!(shows_stop(&h));
    h
}

fn ask(source: &mut Harness, command: u32, symbols: Option<Vec<String>>) {
    source.command(Command::Venue {
        command,
        action: safe_cex_engine::VenueAction::RefreshOrders { symbols },
    });
    assert!(matches!(source.result(command), Some(Ok(_))));
}

/// TEAL-1061: a HyroTrader source used to answer a refresh ask without reading, so a stop
/// changed elsewhere stayed shown until the 5 s poll. `page` stands for any mirror of it.
#[test]
fn a_hyro_source_answers_a_refresh_ask_before_its_poll() {
    for feed in FEEDS {
        for symbols in [None, Some(vec!["BTCUSDT".to_owned()])] {
            let mut source = hyro_source();
            let mut page = frame_fed();
            load(&mut page);
            self::feed(&mut source, &mut page);
            assert!(shows_stop(&page));
            source.advance(1_000.0);
            ask(&mut source, 900, symbols);
            answer_hyro_snapshot(&mut source, &parent_row("100", NO_STOP));
            feed(&mut source, &mut page);
            assert!(!shows_stop(&source) && !shows_stop(&page));
            // A stop set elsewhere shows the same way.
            source.advance(1_000.0);
            ask(&mut source, 901, None);
            answer_hyro_snapshot(&mut source, &parent_row("100", LIVE_STOP));
            feed(&mut source, &mut page);
            assert!(shows_stop(&source) && shows_stop(&page));
        }
    }
}

/// Asks cost at most one snapshot a second, and the last one is always answered.
#[test]
fn hyro_refresh_asks_share_one_spaced_snapshot() {
    let mut source = hyro_source();
    for command in 900..920 {
        ask(&mut source, command, None);
    }
    source.advance(999.0);
    assert!(source.requests.is_empty(), "{:?}", source.paths());
    source.advance(1.0);
    assert_eq!(source.requests.len(), 3, "{:?}", source.paths());
    // These asks arrive while a read that predates them is out: one successor follows.
    for command in 920..940 {
        ask(&mut source, command, None);
    }
    assert_eq!(source.requests.len(), 3);
    answer_hyro_snapshot(&mut source, &parent_row("100", LIVE_STOP));
    assert!(source.requests.is_empty());
    source.advance(1_000.0);
    answer_hyro_snapshot(&mut source, &parent_row("100", NO_STOP));
    assert!(!shows_stop(&source));
    source.advance(1_000.0);
    assert!(source.requests.is_empty(), "nothing is owed any more");
}

/// A failed snapshot keeps its rows and still owes the ask that waited behind it.
#[test]
fn a_hyro_ask_behind_a_failed_snapshot_is_read_again() {
    let mut source = hyro_source();
    source.advance(1_000.0);
    ask(&mut source, 900, None);
    ask(&mut source, 901, None);
    source.respond("/v5/order/realtime", 500, "");
    assert!(shows_stop(&source));
    source.requests.clear();
    source.advance(1_000.0);
    answer_hyro_snapshot(&mut source, &parent_row("100", NO_STOP));
    assert!(!shows_stop(&source));
}

/// An engine that owns its rows confirms the same way, and its own census removes the leg.
#[test]
fn an_engine_that_owns_its_rows_confirms_an_unmodified_clear() {
    for hyro in [false, true] {
        for (left, done) in [(NO_STOP, true), (LIVE_STOP, false)] {
            let mut h = if hyro { hyro_source() } else { source() };
            if !hyro {
                list_orders(&mut h, &parent_row("100", LIVE_STOP));
            }
            h.requests.clear();
            cancel_stop(&mut h, 1, NOT_MODIFIED);
            answer_parent_read(&mut h, &parent_row("100", left));
            if done {
                assert!(matches!(h.result(1), Some(Ok(_))), "{:?}", h.result(1));
            } else {
                unknown(&h, 1);
            }
            assert!(shows_stop(&h), "the point read moves no row");
            h.advance(250.0);
            if hyro {
                answer_hyro_snapshot(&mut h, &parent_row("100", left));
            } else {
                list_orders(&mut h, &parent_row("100", left));
            }
            assert_eq!(shows_stop(&h), !done, "hyro={hyro}");
        }
    }
}
