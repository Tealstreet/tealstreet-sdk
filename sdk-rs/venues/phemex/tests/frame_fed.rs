//! A frame-fed Phemex engine: public instrument metadata only, its account
//! state (settings contexts in VENUE_STATE) from a data source's frames, and
//! each write sent in exactly its planned requests, with no read after it.
mod support;
#[path = "support/unknown_fields.rs"]
mod unknown_fields;
use safe_cex_engine::model::*;
use safe_cex_engine::{Action, Command, Event, HttpRequest, Notice, Response, SocketId};
use safe_cex_venue_phemex::PhemexPerpetuals;
use serde_json::{Value, json};
use support::{Options, PreparedEngine as Engine};

const PRODUCTS: &str = r#"{"code":0,"data":{"perpProductsV2":[{"symbol":"BTCUSDT","type":"PerpetualV2","settleCurrency":"USDT","baseCurrency":"BTC","quoteCurrency":"USDT","qtyStepSize":"0.001","tickSize":"0.1","maxOrderQtyRq":"1","maxLeverage":"100"}]}}"#;
const DAILY: &str = r#"{"error":null,"result":[{"symbol":"BTCUSDT","bidRp":"69000","askRp":"69001","lastRp":"69000","markRp":"69000","indexRp":"69000","openRp":"69000","openInterestRv":"250","fundingRateRr":"0.0001","volumeRq":"10"}]}"#;

#[test]
fn unknown_hook_frame_fed_unknowns_emit_once_and_refusal_emits_zero() {
    for mode in 0..4 {
        let mut e = frame_fed();
        e.apply_frame(1001., &source_snapshot(), true).unwrap();
        e.drain_actions().for_each(drop);
        let actions = command(
            &mut e,
            Command::PlaceOrders {
                command: 77,
                orders: vec![order("hook")],
            },
        );
        let request = requests(&actions).remove(0);
        let status = match mode {
            0 => Some(503),
            1 => None,
            _ => Some(200),
        };
        if let Some(status) = status {
            e.handle(
                1002.,
                Event::HttpResponse {
                    request: request.id,
                    response: Response {
                        status,
                        headers: "",
                        body: if mode == 3 {
                            r#"{"code":11001,"msg":"balance","data":null}"#
                        } else {
                            r#"{"code":100,"msg":"unlisted"}"#
                        },
                    },
                },
            );
        } else {
            e.handle(
                1002.,
                Event::HttpFailed {
                    request: request.id,
                    error: "fixture loss",
                },
            );
        }
        let actions: Vec<_> = e.drain_actions().collect();
        let events: Vec<_> = actions
            .iter()
            .filter_map(|action| match action {
                Action::Notice(Notice::Event(event)) if event.code == "order.outcome_unknown" => {
                    Some(event)
                }
                _ => None,
            })
            .collect();
        assert_eq!(events.len(), usize::from(mode != 3), "mode {mode}");
        if let Some(event) = events.first() {
            unknown_fields::assert_event(event, 77, request.id.0, status);
        }
        assert!(
            requests(&actions).is_empty(),
            "frame-fed: no read, suffix or retry"
        );
        let late = respond(&mut e, &request, &ack(&request, "123").to_string());
        assert!(requests(&late).is_empty());
        assert!(!late.iter().any(|a| matches!(a,
            Action::Notice(Notice::Event(event)) if event.code == "order.outcome_unknown"
        )));
    }
}

fn requests(actions: &[Action]) -> Vec<HttpRequest> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Http(r) => Some(r.clone()),
            _ => None,
        })
        .collect()
}

fn opens_socket(actions: &[Action]) -> bool {
    actions
        .iter()
        .any(|a| matches!(a, Action::WsConnect { .. }))
}

fn respond(e: &mut Engine<PhemexPerpetuals>, r: &HttpRequest, body: &str) -> Vec<Action> {
    e.handle(
        1001.,
        Event::HttpResponse {
            request: r.id,
            response: Response {
                status: 200,
                headers: "",
                body,
            },
        },
    );
    e.drain_actions().collect()
}

fn command(e: &mut Engine<PhemexPerpetuals>, c: Command) -> Vec<Action> {
    e.handle(1000., Event::Command(c));
    e.drain_actions().collect()
}

fn keyed() -> Options {
    Options {
        key: Some("key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    }
}

fn order(id: &str) -> PlaceOrderOpts {
    PlaceOrderOpts {
        symbol: "BTCUSDT".into(),
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        amount: 0.01,
        price: Some(69000.),
        trigger_price: None,
        max_slippage_pct: None,
        stop_loss: None,
        take_profit: None,
        reduce_only: None,
        time_in_force: None,
        trigger_type: None,
        tp_trigger_type: None,
        sl_trigger_type: None,
        client_order_id: Some(id.into()),
        close: None,
        stp_mode: None,
        bybit_bbo: None,
        bybit_slippage_tolerance_ticks: None,
        implied_volatility: None,
        attached_stop_scope: None,
        replaces_order_id: None,
    }
}

fn param(r: &HttpRequest, key: &str) -> Option<String> {
    r.url
        .split_once('?')?
        .1
        .split('&')
        .find_map(|pair| pair.strip_prefix(&format!("{key}=")).map(str::to_owned))
}

fn ack(r: &HttpRequest, id: &str) -> Value {
    json!({"code":0,"data":{"orderID":id,"clOrdID":param(r,"clOrdID"),"symbol":"BTCUSDT","side":param(r,"side"),"posSide":param(r,"posSide"),"orderType":param(r,"ordType"),"orderQtyRq":param(r,"orderQtyRq"),"priceRp":param(r,"priceRp"),"ordStatus":"New","execStatus":"New","timeInForce":"GoodTillCancel"}})
}

/// A frame-fed engine with its public catalogue loaded.
fn frame_fed() -> Engine<PhemexPerpetuals> {
    let mut e = support::prepared_engine(keyed());
    e.set_frame_fed().unwrap();
    e.start(0.);
    let actions: Vec<_> = e.drain_actions().collect();
    let first = requests(&actions);
    assert_eq!(first.len(), 1, "{first:?}");
    assert!(
        first[0].url.contains("/public/products"),
        "{}",
        first[0].url
    );
    assert!(!opens_socket(&actions));
    let after = respond(&mut e, &first[0], PRODUCTS);
    assert!(
        requests(&after).is_empty(),
        "nothing after metadata: {:?}",
        requests(&after)
    );
    assert!(!opens_socket(&after));
    assert!(e.store().loaded().markets);
    e
}

/// A normal (data-source) engine's snapshot once its account read says BTCUSDT is hedged.
fn source_snapshot() -> Vec<u8> {
    source("Hedged").snapshot_frame(1001.).to_vec()
}

/// A normal (data-source) engine whose account read gives BTCUSDT `mode`.
fn source(mode: &str) -> Engine<PhemexPerpetuals> {
    source_with(vec![
        json!({"symbol":"BTCUSDT","currency":"USDT","posMode":mode,"posSide":if mode == "Hedged" { "Long" } else { "Merged" },"size":"0","leverageRr":"-10","crossMargin":true}),
    ])
}

/// A normal (data-source) engine whose USDT account read returns `rows`.
fn source_with(rows: Vec<Value>) -> Engine<PhemexPerpetuals> {
    source_actions(rows).0
}

fn source_actions(rows: Vec<Value>) -> (Engine<PhemexPerpetuals>, Vec<Action>) {
    let mut e = support::prepared_engine(keyed());
    e.start(0.);
    let a: Vec<_> = e.drain_actions().collect();
    let mut a = respond(&mut e, &requests(&a)[0], PRODUCTS);
    let ticker = requests(&a)
        .into_iter()
        .find(|r| r.url.contains("24hr/all"))
        .unwrap();
    a.extend(respond(&mut e, &ticker, DAILY));
    for r in requests(&a)
        .into_iter()
        .filter(|r| !r.url.contains("24hr/all"))
    {
        let currency = if r.url.contains("USDC") {
            "USDC"
        } else {
            "USDT"
        };
        let rows = if currency == "USDT" {
            rows.clone()
        } else {
            vec![]
        };
        let read = respond(
            &mut e,
            &r,
            &json!({"code":0,"data":{"account":{"currency":currency,"accountBalanceRv":"1000","totalUsedBalanceRv":"0"},"positions":rows}}).to_string(),
        );
        a.extend(read);
    }
    a.extend(e.drain_actions());
    (e, a)
}

#[test]
fn a_frame_fed_engine_loads_public_metadata_once_and_refuses_reads() {
    let mut e = frame_fed();
    let a = command(&mut e, Command::FetchAccount { command: 1 });
    assert!(requests(&a).is_empty());
    assert!(
        a.iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. })))
    );
}

#[test]
fn an_ingested_hedge_mode_places_in_exactly_one_request_and_reads_nothing_after() {
    let mut e = frame_fed();
    e.apply_frame(1001., &source_snapshot(), true).unwrap();
    e.drain_actions().for_each(drop);
    let a = command(
        &mut e,
        Command::PlaceOrders {
            command: 1,
            orders: vec![order("caller-1")],
        },
    );
    let sent = requests(&a);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].url.contains("/g-orders/create"), "{}", sent[0].url);
    assert_eq!(
        param(&sent[0], "posSide").as_deref(),
        Some("Long"),
        "hedged buy opens long"
    );
    let a = respond(&mut e, &sent[0], &ack(&sent[0], "real-1").to_string());
    assert!(
        a.iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { .. }))),
        "{a:?}"
    );
    assert!(
        requests(&a).is_empty(),
        "no read after the write: {:?}",
        requests(&a)
    );
}

#[test]
fn a_write_before_the_source_snapshot_has_no_settings_and_sends_nothing() {
    let mut e = frame_fed();
    let a = command(
        &mut e,
        Command::PlaceOrders {
            command: 1,
            orders: vec![order("caller-1")],
        },
    );
    assert!(requests(&a).is_empty());
    assert!(
        a.iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. })))
    );
}

#[test]
fn an_unknown_placement_is_never_re_sent_or_read() {
    let mut e = frame_fed();
    e.apply_frame(1001., &source_snapshot(), true).unwrap();
    e.drain_actions().for_each(drop);
    let a = command(
        &mut e,
        Command::PlaceOrders {
            command: 1,
            orders: vec![order("caller-1")],
        },
    );
    let sent = requests(&a);
    e.handle(
        1002.,
        Event::HttpFailed {
            request: sent[0].id,
            error: "connection reset",
        },
    );
    let a: Vec<_> = e.drain_actions().collect();
    assert!(
        requests(&a).is_empty(),
        "no reconcile read: {:?}",
        requests(&a)
    );
    // The same caller id is refused while its first placement's outcome is unknown.
    let a = command(
        &mut e,
        Command::PlaceOrders {
            command: 2,
            orders: vec![order("caller-1")],
        },
    );
    assert!(requests(&a).is_empty(), "never re-sent: {:?}", requests(&a));
}

/// The page switches BTCUSDT to hedge mode; the venue accepts.
fn switch_to_hedged(e: &mut Engine<PhemexPerpetuals>) {
    let a = command(
        e,
        Command::SetPositionMode {
            command: 7,
            hedged: true,
            symbol: Some("BTCUSDT".into()),
        },
    );
    let sent = requests(&a);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].url.contains("/g-positions/switch-pos-mode-sync"));
    let a = respond(e, &sent[0], r#"{"code":0,"data":null}"#);
    assert!(requests(&a).is_empty(), "no read after the switch");
}

fn placed_pos_side(e: &mut Engine<PhemexPerpetuals>, id: &str) -> Option<String> {
    let a = command(
        e,
        Command::PlaceOrders {
            command: 8,
            orders: vec![order(id)],
        },
    );
    let sent = requests(&a);
    assert_eq!(sent.len(), 1, "one request: {sent:?}");
    param(&sent[0], "posSide")
}

#[test]
fn a_confirmed_position_mode_outlasts_a_stale_source_frame() {
    let mut e = frame_fed();
    let mut oneway = source("OneWay");
    e.apply_frame(1001., oneway.snapshot_frame(1001.), true)
        .unwrap();
    assert!(!e.store().hedged());
    switch_to_hedged(&mut e);
    // The source has not re-read: its snapshot still says one-way.
    e.apply_frame(1002., oneway.snapshot_frame(1002.), true)
        .unwrap();
    e.drain_actions().for_each(drop);
    assert!(e.store().hedged(), "the held mode keeps the hedge flag");
    assert_eq!(
        placed_pos_side(&mut e, "caller-1").as_deref(),
        Some("Long"),
        "the next order uses the new mode"
    );
}

#[test]
fn a_source_frame_with_the_new_mode_releases_the_hold() {
    let mut e = frame_fed();
    let mut oneway = source("OneWay");
    e.apply_frame(1001., oneway.snapshot_frame(1001.), true)
        .unwrap();
    switch_to_hedged(&mut e);
    e.apply_frame(1002., &source_snapshot(), true).unwrap();
    // Released: the source's later one-way read applies at once.
    e.apply_frame(1003., oneway.snapshot_frame(1003.), true)
        .unwrap();
    e.drain_actions().for_each(drop);
    assert_eq!(
        placed_pos_side(&mut e, "caller-1").as_deref(),
        Some("Merged")
    );
}

#[test]
fn refresh_settings_on_a_source_re_reads_the_account_and_writes_nothing() {
    let mut e = source("OneWay");
    let a = command(
        &mut e,
        Command::Venue {
            command: 9,
            action: safe_cex_engine::VenueAction::RefreshSettings {
                symbol: Some("BTCUSDT".into()),
            },
        },
    );
    let sent = requests(&a);
    assert!(!sent.is_empty(), "the account cycle re-reads");
    assert!(
        sent.iter()
            .all(|r| r.method == safe_cex_engine::Method::Get),
        "{sent:?}"
    );
}

#[test]
fn a_source_without_the_symbols_context_does_not_release_a_held_margin_type() {
    let mut e = frame_fed();
    let mut cross = source("OneWay");
    e.apply_frame(1001., cross.snapshot_frame(1001.), true)
        .unwrap();
    let a = command(
        &mut e,
        Command::SetMarginType {
            command: 7,
            symbol: "BTCUSDT".into(),
            isolated: true,
        },
    );
    let sent = requests(&a);
    assert_eq!(sent.len(), 1, "{sent:?}");
    respond(&mut e, &sent[0], r#"{"code":0,"data":null}"#);

    // The source's VENUE_STATE has no BTCUSDT context: that confirms nothing.
    let mut empty = source_with(vec![]);
    e.apply_frame(1002., empty.snapshot_frame(1002.), true)
        .unwrap();
    // A stale one, still cross, must not overwrite the confirmed isolated margin.
    e.apply_frame(1003., cross.snapshot_frame(1003.), true)
        .unwrap();
    e.drain_actions().for_each(drop);
    let a = command(
        &mut e,
        Command::SetLeverage {
            command: 8,
            symbol: "BTCUSDT".into(),
            leverage: 20.,
            side: None,
        },
    );
    let sent = requests(&a);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(
        param(&sent[0], "leverageRr").as_deref(),
        Some("20"),
        "isolated leverage, not a cross-signed one: {}",
        sent[0].url
    );
}

fn landed(filled: f64) -> Order {
    Order {
        id: "landed".into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        price: 69000.,
        amount: 0.01,
        filled,
        remaining: 0.01 - filled,
        reduce_only: false,
        close: None,
        client_order_id: Some("caller-1".into()),
        time_in_force: None,
        last_update: 0.,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}

/// An unknown placement of `caller-1`, then a cancel-all on BTCUSDT, then a
/// source frame showing that placement landed.
fn late_landing(filled: f64) -> Vec<Action> {
    let mut e = frame_fed();
    let mut source = source("Hedged");
    source.store_mut().set_orders(vec![]);
    e.apply_frame(1001., source.snapshot_frame(1001.), true)
        .unwrap();
    e.drain_actions().for_each(drop);
    let a = command(
        &mut e,
        Command::PlaceOrders {
            command: 1,
            orders: vec![order("caller-1")],
        },
    );
    let sent = requests(&a);
    e.handle(
        1002.,
        Event::HttpFailed {
            request: sent[0].id,
            error: "connection reset",
        },
    );
    e.drain_actions().for_each(drop);
    let a = command(
        &mut e,
        Command::CancelSymbolOrders {
            command: 2,
            symbol: "BTCUSDT".into(),
        },
    );
    assert!(
        a.iter().any(
            |a| matches!(a, Action::Notice(Notice::Event(e)) if e.message.contains("caller-1"))
        ),
        "cancel-all warns about the unknown placement: {a:?}"
    );
    source.store_mut().set_orders(vec![landed(filled)]);
    e.apply_frame(1003., source.snapshot_frame(1003.), true)
        .unwrap();
    e.drain_actions().collect()
}

#[test]
fn a_placement_that_lands_after_a_frame_fed_cancel_all_is_canceled() {
    let a = late_landing(0.);
    let cancels: Vec<_> = requests(&a)
        .into_iter()
        .filter(|r| r.method == safe_cex_engine::Method::Delete)
        .collect();
    assert_eq!(cancels.len(), 1, "{:?}", requests(&a));
    assert_eq!(param(&cancels[0], "orderID").as_deref(), Some("landed"));
}

#[test]
fn a_late_placement_that_filled_is_canceled_and_reported() {
    let a = late_landing(0.004);
    assert!(
        requests(&a)
            .iter()
            .any(|r| r.method == safe_cex_engine::Method::Delete),
        "{:?}",
        requests(&a)
    );
    assert!(
        a.iter().any(|a| matches!(a, Action::Notice(Notice::Event(e)) if e.message.contains("landed after cancel-all"))),
        "{a:?}"
    );
}

#[test]
fn an_unreadable_venue_state_warns_once_per_outage_and_keeps_the_last_state() {
    let malformed = |e: &mut Engine<PhemexPerpetuals>, at: f64| {
        let mut w = safe_cex_engine::wire::FrameWriter::new(Vec::new(), at);
        w.venue_state(&[0xff]);
        let frame = w.finish();
        e.apply_frame(at, &frame, false).unwrap();
        e.drain_actions()
            .filter(|a| {
                matches!(a, Action::Notice(Notice::Event(e))
                    if e.code == safe_cex_engine::log::code::STREAM_MALFORMED)
            })
            .count()
    };
    let mut e = frame_fed();
    e.apply_frame(1001., &source_snapshot(), true).unwrap();
    e.drain_actions().for_each(drop);
    assert_eq!(
        malformed(&mut e, 1002.),
        1,
        "the first unreadable state warns"
    );
    assert_eq!(malformed(&mut e, 1003.), 0, "not again for the same outage");
    assert_eq!(
        placed_pos_side(&mut e, "caller-1").as_deref(),
        Some("Long"),
        "the last readable state stays"
    );
    e.apply_frame(1004., &source_snapshot(), true).unwrap();
    e.drain_actions().for_each(drop);
    assert_eq!(malformed(&mut e, 1005.), 1, "a new outage warns again");
}

/// The source commits a read of BTCUSDT sent at `sent`: its rows, and their cover.
fn read_orders(source: &mut Engine<PhemexPerpetuals>, sent: f64, rows: Vec<Order>) {
    let store = source.store_mut();
    let read = safe_cex_engine::order_read_cover::OrderReadMark {
        seq: store.order_read_sequence(),
        sent,
        epoch: 0,
    };
    let scope = safe_cex_engine::order_read_cover::OrderReadScope::Symbols(&["BTCUSDT"]);
    store.commit_orders_read(read, scope, |_| true, rows, &[]);
}

/// A page whose source has loaded empty orders, with `caller-1` lost and a
/// cancel-all on BTCUSDT covering it.
fn lost_and_canceled() -> (Engine<PhemexPerpetuals>, Engine<PhemexPerpetuals>) {
    let mut e = frame_fed();
    let mut source = source("Hedged");
    source.store_mut().set_orders(vec![]);
    e.apply_frame(1001., source.snapshot_frame(1001.), true)
        .unwrap();
    e.drain_actions().for_each(drop);
    let sent = requests(&command(
        &mut e,
        Command::PlaceOrders {
            command: 1,
            orders: vec![order("caller-1")],
        },
    ));
    e.handle(
        1002.,
        Event::HttpFailed {
            request: sent[0].id,
            error: "connection reset",
        },
    );
    e.drain_actions().for_each(drop);
    command(
        &mut e,
        Command::CancelSymbolOrders {
            command: 2,
            symbol: "BTCUSDT".into(),
        },
    );
    (e, source)
}

fn warned_about(actions: &[Action], text: &str) -> bool {
    actions
        .iter()
        .any(|a| matches!(a, Action::Notice(Notice::Event(e)) if e.message.contains(text)))
}

#[test]
fn a_lost_placement_ends_once_a_source_frame_covers_its_signed_expiry() {
    let (mut e, mut source) = lost_and_canceled();
    // A frame written before the signed expiry proves nothing: still refused.
    e.apply_frame(1003., source.snapshot_frame(1003.), true)
        .unwrap();
    e.drain_actions().for_each(drop);
    let a = command(
        &mut e,
        Command::PlaceOrders {
            command: 3,
            orders: vec![order("caller-1")],
        },
    );
    assert!(requests(&a).is_empty(), "{:?}", requests(&a));

    // One from a read sent well past it, without the order: it never landed.
    let late = 10_000_000.;
    read_orders(&mut source, late, vec![]);
    e.apply_frame(late, source.snapshot_frame(late), true)
        .unwrap();
    e.drain_actions().for_each(drop);
    let a = command(
        &mut e,
        Command::CancelSymbolOrders {
            command: 4,
            symbol: "BTCUSDT".into(),
        },
    );
    assert!(
        !warned_about(&a, "caller-1"),
        "no repeated unknown-outcome warning: {a:?}"
    );
    let a = command(
        &mut e,
        Command::PlaceOrders {
            command: 5,
            orders: vec![order("caller-1")],
        },
    );
    assert_eq!(requests(&a).len(), 1, "the clOrdID is free again: {a:?}");
}

#[test]
fn a_create_ack_does_not_reopen_an_order_an_orders_frame_showed_closed() {
    let mut e = frame_fed();
    let mut source = source("Hedged");
    source.store_mut().set_orders(vec![]);
    e.apply_frame(1001., source.snapshot_frame(1001.), true)
        .unwrap();
    e.drain_actions().for_each(drop);
    let sent = requests(&command(
        &mut e,
        Command::PlaceOrders {
            command: 1,
            orders: vec![order("caller-1")],
        },
    ));
    // The source sees it fill before the page's ack arrives.
    let mut filled = landed(0.01);
    filled.id = "real-1".into();
    filled.status = OrderStatus::Closed;
    read_orders(&mut source, 1001., vec![filled]);
    e.apply_frame(1001., source.snapshot_frame(1001.), true)
        .unwrap();
    respond(&mut e, &sent[0], &ack(&sent[0], "real-1").to_string());
    assert_eq!(
        e.store().order("real-1").map(|o| o.status),
        Some(OrderStatus::Closed)
    );
}

#[test]
fn a_foreign_symbol_cover_cannot_release_the_lost_btc_placement() {
    let (mut e, mut source) = lost_and_canceled();
    let late = 10_000_000.;
    let store = source.store_mut();
    let read = safe_cex_engine::order_read_cover::OrderReadMark {
        seq: store.order_read_sequence(),
        sent: late,
        epoch: 0,
    };
    store.commit_orders_read(
        read,
        safe_cex_engine::order_read_cover::OrderReadScope::Symbols(&["ETHUSDC"]),
        |_| true,
        vec![],
        &[],
    );
    e.apply_frame(late, source.snapshot_frame(late), true)
        .unwrap();
    e.drain_actions().for_each(drop);
    let a = command(
        &mut e,
        Command::PlaceOrders {
            command: 3,
            orders: vec![order("caller-1")],
        },
    );
    assert!(
        requests(&a).is_empty(),
        "ETH's cover cannot forget BTC's lost placement"
    );
    read_orders(&mut source, late + 1_000., vec![]);
    e.apply_frame(late + 1_000., source.snapshot_frame(late + 1_000.), true)
        .unwrap();
    e.drain_actions().for_each(drop);
    let a = command(
        &mut e,
        Command::PlaceOrders {
            command: 4,
            orders: vec![order("caller-1")],
        },
    );
    assert_eq!(requests(&a).len(), 1, "BTC's own fresh cover retires it");
}

/// A frame-fed page whose source shows `old`, a plain resting BTCUSDT limit at 69000.
fn frame_fed_resting() -> (Engine<PhemexPerpetuals>, Engine<PhemexPerpetuals>) {
    let mut e = frame_fed();
    let mut source = source("OneWay");
    source.store_mut().set_orders(vec![Order {
        id: "old".into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        price: 69000.,
        amount: 0.1,
        filled: 0.,
        remaining: 0.1,
        reduce_only: false,
        close: None,
        client_order_id: Some("old".into()),
        time_in_force: Some(TimeInForce::GoodTillCancel),
        last_update: 0.,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }]);
    e.apply_frame(1001., source.snapshot_frame(1001.), true)
        .unwrap();
    e.drain_actions().for_each(drop);
    (e, source)
}

/// TEAL-1409: with another order unconfirmed, a stop's trigger moves with one native replace; a
/// resize would cancel it first, so it stays.
#[test]
fn a_held_symbol_moves_a_stops_trigger_but_not_its_size() {
    for (price, amount, moves) in [
        (Some(67900.), None, true),
        (None, Some(0.05), false),
        (Some(67900.), Some(0.05), false),
    ] {
        let (mut e, mut source) = frame_fed_resting();
        let mut stop = source.store().order("old").unwrap().clone();
        stop.kind = OrderType::StopLoss;
        stop.side = OrderSide::Sell;
        stop.reduce_only = true;
        source.store_mut().set_orders(vec![stop]);
        e.apply_frame(1001., source.snapshot_frame(1001.), true)
            .unwrap();
        e.hold_orders(1001., "BTCUSDT", 1001., 600_000., "old");
        e.drain_actions().for_each(drop);
        let actions = command(
            &mut e,
            Command::AmendOrder {
                command: 1,
                id: "old".into(),
                price,
                amount,
            },
        );
        let sent = requests(&actions);
        assert_eq!(sent.len(), usize::from(moves), "{actions:?}");
        assert!(sent.iter().all(|r| r.url.contains("/g-orders/replace?")));
    }
}

/// Moves `old` to 67900 with one native replace, which Phemex accepts (PendingReplace).
fn accept_replace(e: &mut Engine<PhemexPerpetuals>) -> Vec<Action> {
    let sent = requests(&command(
        e,
        Command::AmendOrder {
            command: 1,
            id: "old".into(),
            price: Some(67900.),
            amount: None,
        },
    ));
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(
        sent[0].url.contains("/g-orders/replace?"),
        "{}",
        sent[0].url
    );
    let a = respond(
        e,
        &sent[0],
        r#"{"code":0,"msg":"","data":{"bizError":0,"orderID":"old","clOrdID":"old","symbol":"BTCUSDT","side":"Buy","orderType":"Limit","priceRp":"67900","orderQtyRq":"0.1","timeInForce":"GoodTillCancel","cumQtyRq":"0","leavesQtyRq":"0.1","execStatus":"PendingReplace","ordStatus":"New"}}"#,
    );
    assert!(requests(&a).is_empty(), "frame-fed: no census read");
    assert_eq!(e.store().order("old").unwrap().price, 69000.);
    a
}

fn resize_at(e: &mut Engine<PhemexPerpetuals>, now: f64) -> Vec<Action> {
    e.handle(
        now,
        Event::Command(Command::AmendOrder {
            command: 2,
            id: "old".into(),
            price: None,
            amount: Some(0.2),
        }),
    );
    e.drain_actions().collect()
}

fn refused(actions: &[Action]) -> Option<String> {
    actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { error, .. }) => Some(error.message.clone()),
        _ => None,
    })
}

/// Review on #4042 at b255b2b4: frame-fed, the accepted replace moves no row and no
/// census runs, so a resize, which re-places at the row's price, would send 69000 and
/// undo the accepted 67900. It waits until the source's frame shows the accepted price.
#[test]
fn a_frame_fed_resize_waits_for_the_source_to_show_an_accepted_price() {
    let (mut e, mut source) = frame_fed_resting();
    accept_replace(&mut e);
    let early = resize_at(&mut e, 1100.);
    assert!(requests(&early).is_empty(), "{:?}", requests(&early));
    assert!(
        refused(&early).is_some_and(|message| message.contains("still confirming")),
        "{early:?}"
    );
    source
        .store_mut()
        .update_order("old", |order| order.price = 67900.);
    e.apply_frame(1200., source.snapshot_frame(1200.), true)
        .unwrap();
    e.drain_actions().for_each(drop);
    let cancel = requests(&resize_at(&mut e, 1300.));
    assert_eq!(
        cancel.len(),
        1,
        "the shown price lifts the wait: {cancel:?}"
    );
    assert!(
        cancel[0].url.contains("/g-orders/cancel?"),
        "{}",
        cancel[0].url
    );
}

/// A source that never shows the accepted price: at its deadline the amend is
/// reported unconfirmed once and its wait ends, rather than refusing edits forever.
#[test]
fn a_frame_fed_accepted_price_never_shown_is_reported_at_its_deadline() {
    let (mut e, _source) = frame_fed_resting();
    let ack = accept_replace(&mut e);
    let deadline = ack
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == 1001. + 30_000. => Some(*timer),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no amend deadline: {ack:?}"));
    assert!(refused(&resize_at(&mut e, 20_000.)).is_some());
    e.handle(31_001., Event::TimerFired { timer: deadline });
    let reported: Vec<_> = e.drain_actions().collect();
    assert_eq!(
        reported
            .iter()
            .filter(|a| matches!(a, Action::Notice(Notice::Event(event)) if event.message.contains("order old was amended")))
            .count(),
        1,
        "{reported:?}"
    );
    let cancel = requests(&resize_at(&mut e, 31_100.));
    assert_eq!(
        cancel.len(),
        1,
        "the retired amend no longer holds the resize"
    );
}

/// A hedged long's data source with its private stream logged in.
fn streaming_source() -> (Engine<PhemexPerpetuals>, SocketId) {
    let (mut e, actions) = source_actions(vec![json!({
        "symbol":"BTCUSDT","currency":"USDT","posMode":"Hedged","posSide":"Long","side":"Buy",
        "size":"0.1","avgEntryPriceRp":"69000","leverageRr":"-10","crossMargin":true
    })]);
    let socket = actions
        .iter()
        .find_map(|a| match a {
            Action::WsConnect {
                socket,
                channel: Some(safe_cex_engine::SocketChannel::Private),
                ..
            } => Some(*socket),
            _ => None,
        })
        .expect("private socket");
    e.handle(1001., Event::WsOpened { socket });
    e.handle(
        1001.,
        Event::WsMessage {
            socket,
            text: r#"{"id":999,"result":{"status":"success"}}"#,
        },
    );
    e.drain_actions().for_each(drop);
    (e, socket)
}

/// Frame-fed, a moved stop's command waits for the source frame that shows the new trigger:
/// one open row under one id throughout, one write, and no unconfirmed report. The source
/// reads the live rows `tests/trading/native_amend.rs` documents.
#[test]
fn a_moved_stop_answers_once_a_frame_shows_its_trigger() {
    let live: Value = serde_json::from_str(include_str!("trading/stop_move_frames.json")).unwrap();
    for (kind, from, to) in [
        ("sized", 68000., 67900.),
        ("wholePosition", 68000., 67900.),
        ("takeProfit", 71000., 71100.),
    ] {
        let mut e = frame_fed();
        let (mut source, socket) = streaming_source();
        let mut relay = |e: &mut Engine<PhemexPerpetuals>, now: f64, step: &str| {
            let text = json!({
                "type":"incremental","timestamp":2_000_000_000_u64,"orders_p":[live[kind][step]]
            })
            .to_string();
            source.handle(
                now,
                Event::WsMessage {
                    socket,
                    text: &text,
                },
            );
            source.drain_actions().for_each(drop);
            e.apply_frame(now, source.snapshot_frame(now), true)
                .unwrap();
            e.drain_actions().collect::<Vec<_>>()
        };
        relay(&mut e, 1002., "created");
        assert_one_open(&e, from);
        let sent = command(
            &mut e,
            Command::AmendOrder {
                command: 1,
                id: "old".into(),
                price: Some(to),
                amount: None,
            },
        );
        assert!(refused(&sent).is_none(), "{:?}", refused(&sent));
        let sent = requests(&sent);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(
            sent[0].url.contains("/g-orders/replace?"),
            "{}",
            sent[0].url
        );
        assert_eq!(param(&sent[0], "posSide").as_deref(), Some("Long"));
        let mut seen = respond(
            &mut e,
            &sent[0],
            r#"{"code":0,"msg":"","data":{"bizError":0,"orderID":"","clOrdID":"","symbol":"UNSPECIFIED","side":"None","actionTimeNs":0,"transactTimeNs":0,"orderType":"UNSPECIFIED","priceRp":"","orderQtyRq":"","timeInForce":"UNSPECIFIED","cumQtyRq":"","leavesQtyRq":"","stopDirection":"UNSPECIFIED","stopPxRp":"","trigger":"UNSPECIFIED","execStatus":"Init","ordStatus":"Created","execInst":"None"}}"#,
        );
        assert!(!answered(&seen), "{kind}: the old trigger still shows");
        assert_one_open(&e, from);
        // A frame from before the move proves nothing.
        seen.extend(relay(&mut e, 1003., "created"));
        assert!(!answered(&seen), "{kind}");
        assert_one_open(&e, from);
        seen.extend(relay(&mut e, 1004., "moved"));
        assert!(answered(&seen), "{kind}: {seen:?}");
        assert_one_open(&e, to);
        for timer in timers(&seen) {
            e.handle(40_000., Event::TimerFired { timer });
            seen.extend(e.drain_actions());
        }
        assert!(requests(&seen).is_empty(), "{kind}: one write, no read");
        assert!(
            !seen.iter().any(|a| matches!(a,
                Action::Notice(Notice::Event(event)) if event.message.contains("order old was amended"))),
            "{kind}: {seen:?}"
        );
        assert_one_open(&e, to);
    }
}

fn answered(actions: &[Action]) -> bool {
    actions
        .iter()
        .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 1, .. })))
}

fn timers(actions: &[Action]) -> Vec<safe_cex_engine::TimerId> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::SetTimer { timer, .. } => Some(*timer),
            _ => None,
        })
        .collect()
}

#[track_caller]
fn assert_one_open(e: &Engine<PhemexPerpetuals>, trigger: f64) {
    let rows: Vec<_> = e
        .store()
        .orders()
        .iter()
        .map(|order| (order.id.as_str(), order.status, order.price))
        .collect();
    assert_eq!(rows, [("old", OrderStatus::Open, trigger)]);
}
