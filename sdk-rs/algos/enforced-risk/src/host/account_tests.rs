use safe_cex_engine::model as engine;
use serde_json::{Value, json};

use super::*;

const SYMBOL: &str = "BTCUSDT";
const NOW: f64 = 1_765_000_000_000.0;

fn engine_market() -> engine::Market {
    engine::Market {
        id: SYMBOL.into(),
        symbol: SYMBOL.into(),
        pretty_symbol: None,
        base: "BTC".into(),
        quote: "USDT".into(),
        active: true,
        precision: engine::Precision {
            amount: 0.001,
            price: 0.1,
        },
        limits: engine::Limits {
            amount: engine::MinMax {
                min: 0.001,
                max: 100.0,
            },
            leverage: engine::MinMax {
                min: 1.0,
                max: 100.0,
            },
            price: None,
        },
        contract_size: Some(1.0),
        is_expiring: None,
        is_inverse: Some(false),
        is_spot: None,
        is_perpetual: Some(true),
        is_read_only: None,
        isolated_only: None,
        reduce_only_market: false,
        taker_fee: Some(0.0005),
        maker_fee: None,
    }
}

fn long(contracts: f64) -> engine::Position {
    engine::Position {
        id: format!("{SYMBOL}:long"),
        symbol: SYMBOL.into(),
        side: engine::PositionSide::Long,
        entry_price: 60_000.0,
        notional: contracts * 60_000.0,
        leverage: 10.0,
        margin_type: None,
        position_mode: Some(engine::PositionMode::Oneway),
        unrealized_pnl: 0.0,
        realized_pnl: None,
        contracts,
        liquidation_price: f64::NAN,
        margin_size: None,
        last_update: None,
    }
}

/// A loaded bybit account: 10,000 USDT, BTCUSDT at 60,000, holding `position`.
fn store(position: Option<engine::Position>) -> AlgoStore {
    let mut store = AlgoStore {
        venue: "bybit".into(),
        balance: Some(engine::Balance {
            used: 0.0,
            free: 10_000.0,
            total: 10_000.0,
            upnl: 0.0,
        }),
        loaded: Some(engine::Loaded {
            balance: true,
            orders: true,
            markets: true,
            tickers: true,
            positions: true,
            positions_complete: true,
            orders_stale: false,
            positions_stale: false,
        }),
        positions: position.into_iter().collect(),
        ..AlgoStore::default()
    };
    store.markets.insert(SYMBOL.into(), engine_market());
    store.tickers.insert(
        SYMBOL.into(),
        engine::Ticker {
            symbol: SYMBOL.into(),
            bid: 59_999.9,
            ask: 60_000.1,
            last: 60_000.0,
            mark: 60_000.0,
            index: 60_000.0,
            ..engine::Ticker::default()
        },
    );
    store
}

fn policy(mode: Value) -> PolicyRecord {
    serde_json::from_value(json!({ "mode": mode })).unwrap()
}

fn enforced(auto_stop_loss: bool) -> PolicyRecord {
    policy(json!({
        "enabled": true,
        "maxLoss": { "kind": "percentOfAdjustedBalance", "value": 1 },
        "autoStopLoss": auto_stop_loss,
    }))
}

fn opening(policy: PolicyRecord, native_size: f64) -> OpeningRequest {
    serde_json::from_value(json!({
        "account": "main",
        "symbol": SYMBOL,
        "policy": {},
        "candidate": {
            "side": "buy",
            "legs": [{ "price": 60_000.0, "nativeSize": native_size, "marketFilled": true }],
        },
        "gateMode": "refuse",
        "now": NOW,
    }))
    .map(|request: OpeningRequest| OpeningRequest { policy, ..request })
    .unwrap()
}

fn auto_stop(policy: PolicyRecord) -> AutoStopRequest {
    AutoStopRequest {
        account: "main".into(),
        symbol: SYMBOL.into(),
        side: PositionSide::Long,
        policy,
        now: NOW,
        extra_entries: Vec::new(),
        farthest_brackets: PerSide::default(),
        stop_terms: Vec::new(),
        reservations: None,
        in_progress_orders: Vec::new(),
        ownership_reader: None,
        owner_lifetime: None,
        positions_requested_at: None,
        positions_undated: 0,
        private_live: false,
    }
}

#[test]
fn a_market_the_store_does_not_list_has_no_answer() {
    let empty = AlgoStore::default();
    let extras = StoreExtras::default();
    assert_eq!(
        decide_opening(
            &mut RiskSession::default(),
            &empty,
            &extras,
            &opening(enforced(true), 0.1)
        ),
        OpeningAnswer::NoMarket
    );
    assert_eq!(
        plan_auto_stop(
            &mut RiskSession::default(),
            &empty,
            &extras,
            &auto_stop(enforced(true))
        ),
        AutoStopAnswer::NoMarket
    );
}

#[test]
fn an_account_the_policy_leaves_off_sends_the_order_as_it_is() {
    let answer = decide_opening(
        &mut RiskSession::default(),
        &store(None),
        &StoreExtras::default(),
        &opening(policy(json!({})), 0.1),
    );
    let wire = serde_json::to_value(&answer).unwrap();
    assert_eq!(wire["kind"], "decision", "{wire}");
    assert_eq!(wire["outcome"]["send"], true, "{wire}");
    assert_eq!(wire["outcome"]["nativeSize"], 0.1, "{wire}");
    assert_eq!(wire["autoSized"], false, "{wire}");
    assert_eq!(
        plan_auto_stop(
            &mut RiskSession::default(),
            &store(None),
            &StoreExtras::default(),
            &auto_stop(policy(json!({})))
        ),
        AutoStopAnswer::NotPlanned
    );
}

#[test]
fn an_unstopped_opening_past_the_max_loss_is_refused_with_its_key() {
    let answer = decide_opening(
        &mut RiskSession::default(),
        &store(None),
        &StoreExtras::default(),
        &opening(enforced(false), 10.0),
    );
    let wire = serde_json::to_value(&answer).unwrap();
    assert_eq!(wire["kind"], "decision", "{wire}");
    assert_eq!(wire["outcome"]["send"], false, "{wire}");
}

#[test]
fn auto_sl_prices_an_opening_and_the_held_side_from_the_store() {
    let flat = store(None);
    let answer = decide_opening(
        &mut RiskSession::default(),
        &flat,
        &StoreExtras::default(),
        &opening(enforced(true), 0.01),
    );
    let wire = serde_json::to_value(&answer).unwrap();
    assert_eq!(wire["kind"], "decision", "{wire}");
    assert_eq!(wire["outcome"]["send"], true, "{wire}");
    assert!(wire["autoStop"]["price"].as_f64().is_some(), "{wire}");
    assert_eq!(
        wire["candidate"]["attachedStop"], wire["autoStop"]["price"],
        "{wire}"
    );

    // a held side whose first stop is still to come takes an add (TEAL-1049)
    let mut held = store(Some(long(0.1)));
    let wire = opening_wire(&held, &opening(enforced(true), 0.01));
    assert!(sends(&wire), "{wire}");
    // Orderly places none by itself, so the add is refused, naming why
    held.venue = "woofi".into();
    let wire = opening_wire(&held, &opening(enforced(true), 0.01));
    assert_eq!(wire["outcome"]["send"], false, "{wire}");
    assert_eq!(
        wire["worded"]["key"], "trade.enforced-risk-runtime-auto-no-stop-yet",
        "{wire}"
    );

    held.venue = "bybit".into();
    let AutoStopAnswer::Plan {
        result,
        open,
        frozen,
        ..
    } = plan_auto_stop(
        &mut RiskSession::default(),
        &held,
        &StoreExtras::default(),
        &auto_stop(enforced(true)),
    )
    else {
        panic!("the held long is planned");
    };
    assert_eq!(open, Some(true));
    let AutoStopOrRefused::Price(at) = result else {
        panic!("the long is priced: {result:?}");
    };
    assert!(at.price > 0.0 && at.price < 60_000.0, "{at:?}");
    assert!(frozen["main"][SYMBOL]["long"].is_object(), "{frozen}");
}

#[test]
fn another_symbols_liquidation_never_bounds_the_stop() {
    let alone = plan_auto_stop(
        &mut RiskSession::default(),
        &store(Some(long(0.1))),
        &StoreExtras::default(),
        &auto_stop(enforced(true)),
    );
    // an ETH long listed first, liquidating just under the market
    let mut both = store(Some(long(0.1)));
    let mut eth = long(1.0);
    eth.id = "ETHUSDT:long".into();
    eth.symbol = "ETHUSDT".into();
    eth.liquidation_price = 59_990.0;
    both.positions.insert(0, eth);
    let with_eth = plan_auto_stop(
        &mut RiskSession::default(),
        &both,
        &StoreExtras::default(),
        &auto_stop(enforced(true)),
    );
    assert!(matches!(alone, AutoStopAnswer::Plan { .. }), "{alone:?}");
    assert_eq!(with_eth, alone);
}

#[test]
fn a_send_the_store_does_not_show_yet_counts_against_the_opening() {
    // a stopped 0.01 BTC long risks 10 USDT of the 100 USDT budget
    let mut alone = opening(enforced(false), 0.01);
    alone.candidate.attached_stop = Some(59_000.0);
    let answer = serde_json::to_value(decide_opening(
        &mut RiskSession::default(),
        &store(None),
        &StoreExtras::default(),
        &alone,
    ))
    .unwrap();
    assert_eq!(answer["outcome"]["send"], true, "{answer}");

    // the host's own opening, sent but not in the store yet, already risks 100 USDT
    let in_flight: OpeningRequest = serde_json::from_value(json!({
        "account": "main",
        "symbol": SYMBOL,
        "policy": {},
        "candidate": {
            "side": "buy",
            "legs": [{ "price": 60_000.0, "nativeSize": 0.01, "marketFilled": true }],
            "attachedStop": 59_000.0,
        },
        "gateMode": "refuse",
        "now": NOW,
        "extraEntries": [{
            "price": 60_000.0, "nativeSize": 0.1, "marketFilled": true, "side": "buy", "stop": 59_000.0,
        }],
    }))
    .unwrap();
    let answer = serde_json::to_value(decide_opening(
        &mut RiskSession::default(),
        &store(None),
        &StoreExtras::default(),
        &OpeningRequest {
            policy: enforced(false),
            ..in_flight
        },
    ))
    .unwrap();
    assert_eq!(answer["outcome"]["send"], false, "{answer}");
}

/// The owned whole stop for a held long: a reduce-only sell stop at `price`, on the owned record.
fn owned_long_stop(price: f64) -> (engine::Order, Value) {
    let mut stop = engine::CancelOrderRef {
        id: "sl".into(),
        symbol: SYMBOL.into(),
    }
    .limit_stand_in();
    stop.kind = engine::OrderType::StopLoss;
    stop.side = engine::OrderSide::Sell;
    stop.price = price;
    stop.amount = 0.1;
    stop.remaining = 0.1;
    stop.reduce_only = true;
    stop.close = Some(true);
    (
        stop,
        json!({ "ids": { "main": { "sl": NOW - 60_000.0 } }, "fresh": true }),
    )
}

fn opening_wire(store: &AlgoStore, request: &OpeningRequest) -> Value {
    serde_json::to_value(decide_opening(
        &mut RiskSession::default(),
        store,
        &StoreExtras::default(),
        request,
    ))
    .unwrap()
}

fn sends(wire: &Value) -> bool {
    wire["kind"] == "decision" && wire["outcome"]["send"] == true
}

#[test]
fn an_add_is_held_to_the_max_loss_frozen_when_the_side_opened() {
    let mut held = store(Some(long(0.1)));
    let (stop, owned) = owned_long_stop(59_400.0);
    held.orders.push(stop);
    let mut policy = enforced(true);
    policy.owned = owned;
    let mut request = opening(policy.clone(), 0.01);
    let stop_of = |request: &OpeningRequest| {
        let wire = opening_wire(&held, request);
        wire["autoStop"]["price"]
            .as_f64()
            .unwrap_or_else(|| panic!("the add has an auto stop: {wire}"))
    };
    let live = stop_of(&request);

    request.policy.frozen = json!({ "main": { SYMBOL: { "long": {
        "value": 50.0,
        "from": { "kind": "percentOfAdjustedBalance", "value": 1 },
    } } } });
    let frozen = stop_of(&request);
    assert!(
        frozen > live,
        "half the max loss sits nearer: {frozen} vs {live}"
    );
}

#[test]
fn an_unread_bracket_is_priced_at_the_hosts_farthest_record() {
    let mut held = store(Some(long(0.1)));
    held.orders.push(owned_long_stop(59_400.0).0);
    let mut resting = engine::CancelOrderRef {
        id: "entry".into(),
        symbol: SYMBOL.into(),
    }
    .limit_stand_in();
    resting.side = engine::OrderSide::Buy;
    resting.price = 59_900.0;
    resting.amount = 0.01;
    resting.remaining = 0.01;
    held.orders.push(resting);
    let mut policy = enforced(false);
    policy.planned_stops =
        serde_json::from_value(json!({ "main": { SYMBOL: { "long": 59_400.0 } } })).unwrap();
    let mut request = opening(policy, 0.01);

    // no record: the unread bracket is unknown, never assumed to be the plan
    let wire = opening_wire(&held, &request);
    assert!(!sends(&wire), "{wire}");
    assert_eq!(
        wire["outcome"]["decision"]["reason"], "unknownBracket",
        "{wire}"
    );

    request.farthest_brackets.long = Some(59_400.0);
    let wire = opening_wire(&held, &request);
    assert!(sends(&wire), "recorded at the plan, the add fits: {wire}");

    request.farthest_brackets.long = Some(58_000.0);
    let wire = opening_wire(&held, &request);
    assert!(!sends(&wire), "{wire}");
}

#[test]
fn a_stop_amend_in_flight_is_priced_at_its_farther_trigger() {
    let mut held = store(Some(long(0.1)));
    held.orders.push(owned_long_stop(59_400.0).0);
    let mut request = opening(enforced(false), 0.01);
    request.gate_mode = GateMode::Cap;
    request.candidate.attached_stop = Some(59_400.0);
    let wire = opening_wire(&held, &request);
    assert_eq!(wire["outcome"]["nativeSize"], 0.01, "{wire}");

    // the host moved the stop to 59,080; the store still shows 59,400
    request.stop_terms = vec![
        serde_json::from_value(json!({
            "id": "sl", "symbol": SYMBOL, "price": 59_080.0, "nativeSize": 0.1, "whole": true,
        }))
        .unwrap(),
    ];
    let wire = opening_wire(&held, &request);
    let sent = wire["outcome"]["nativeSize"].as_f64().unwrap_or(0.0);
    assert!(sent < 0.01, "{wire}");
}

#[test]
fn a_traders_stop_outside_auto_sl_rides_a_resting_order_only_where_the_venue_rests_it() {
    let mut flat = store(None);
    flat.venue = "phemex".into();
    let mut request = opening(enforced(false), 0.01);
    request.candidate.legs[0].price = 59_900.0;
    request.candidate.legs[0].market_filled = false;
    request.candidate.attached_stop = Some(59_400.0);
    let wire = opening_wire(&flat, &request);
    assert_eq!(
        wire["outcome"]["decision"]["reason"], "restingNeedsStop",
        "{wire}"
    );
}

#[test]
fn an_excluded_side_gets_no_auto_stop() {
    let mut policy = enforced(true);
    policy.excluded = json!({ "main": { SYMBOL: { "long": true } } });
    let wire = opening_wire(&store(None), &opening(policy.clone(), 0.01));
    assert!(wire["autoStop"].is_null(), "{wire}");
    assert!(wire["candidate"]["attachedStop"].is_null(), "{wire}");

    let held = store(Some(long(0.1)));
    assert_eq!(
        plan_auto_stop(
            &mut RiskSession::default(),
            &held,
            &StoreExtras::default(),
            &auto_stop(policy)
        ),
        AutoStopAnswer::NotPlanned
    );
    // a side the turn-on left pending is not judged yet (TEAL-1039)
    let mut pending = enforced(true);
    pending.excluded = json!({ "main": { SYMBOL: { "long": "pending" } } });
    assert_eq!(
        plan_auto_stop(
            &mut RiskSession::default(),
            &held,
            &StoreExtras::default(),
            &auto_stop(pending)
        ),
        AutoStopAnswer::NotPlanned
    );
    // enforcement on, Auto SL off: the maintainer does not run
    assert_eq!(
        plan_auto_stop(
            &mut RiskSession::default(),
            &held,
            &StoreExtras::default(),
            &auto_stop(enforced(false))
        ),
        AutoStopAnswer::NotPlanned
    );
}

#[test]
fn a_limit_entry_carries_the_planned_stop_where_the_venue_rests_it() {
    let mut flat = store(None);
    flat.venue = "hyperliquid".into();
    let mut policy = enforced(false);
    policy.planned_stops =
        serde_json::from_value(json!({ "main": { SYMBOL: { "long": 59_400.0 } } })).unwrap();
    let mut request = opening(policy, 0.01);
    request.candidate.legs[0].price = 59_900.0;
    request.candidate.legs[0].market_filled = false;
    let wire = opening_wire(&flat, &request);
    assert!(sends(&wire), "{wire}");
    assert_eq!(
        wire["outcome"]["sends"][0]["bracketStop"], 59_400.0,
        "{wire}"
    );
}

#[test]
fn auto_sl_prices_a_side_with_the_hosts_sends_not_in_the_store_yet() {
    let held = store(Some(long(0.05)));
    let price = |request: &AutoStopRequest| match plan_auto_stop(
        &mut RiskSession::default(),
        &held,
        &StoreExtras::default(),
        request,
    ) {
        AutoStopAnswer::Plan {
            result: AutoStopOrRefused::Price(at),
            ..
        } => at.price,
        other => panic!("the held long is priced: {other:?}"),
    };
    let alone = price(&auto_stop(enforced(true)));
    let mut request = auto_stop(enforced(true));
    request.extra_entries = vec![
        serde_json::from_value(json!({
            "price": 60_000.0, "nativeSize": 0.05, "marketFilled": true, "side": "buy",
        }))
        .unwrap(),
    ];
    let with_send = price(&request);
    assert!(
        with_send > alone,
        "twice the size sits nearer: {with_send} vs {alone}"
    );
}

#[test]
fn a_null_planned_stops_record_reads_as_none() {
    let policy: PolicyRecord = serde_json::from_value(json!({ "plannedStops": null })).unwrap();
    assert!(policy.planned_stops.is_empty());
}

#[test]
fn an_opening_only_order_is_never_credited_as_closing() {
    let mut held = store(Some(long(0.1)));
    held.markets.get_mut(SYMBOL).unwrap().reduce_only_market = true;
    held.orders.push(owned_long_stop(59_400.0).0);
    let mut request = opening(enforced(false), 0.05);
    request.candidate.side = OrderSide::Sell;
    let wire = opening_wire(&held, &request);
    assert!(sends(&wire), "a plain sell reduces the long: {wire}");

    // a program's opening order: the long it reads may already be closing
    request.opening = true;
    let wire = opening_wire(&held, &request);
    assert!(!sends(&wire), "{wire}");
}

#[test]
fn a_stop_not_yet_at_the_venue_protects_nothing() {
    let mut held = store(Some(long(0.1)));
    let (mut stop, _) = owned_long_stop(59_400.0);
    stop.status = engine::OrderStatus::Creating;
    held.orders.push(stop);
    let mut request = opening(enforced(false), 0.01);
    request.candidate.attached_stop = Some(59_400.0);
    let wire = opening_wire(&held, &request);
    assert!(!sends(&wire), "{wire}");

    held.orders[0].status = engine::OrderStatus::Open;
    assert!(
        sends(&opening_wire(&held, &request)),
        "an open stop covers the long"
    );
}

#[test]
fn an_entry_is_priced_at_every_bracket_the_hosts_ledger_knows() {
    let mut held = store(Some(long(0.1)));
    held.orders.push(owned_long_stop(59_400.0).0);
    let mut entry = engine::CancelOrderRef {
        id: "entry".into(),
        symbol: SYMBOL.into(),
    }
    .limit_stand_in();
    entry.side = engine::OrderSide::Buy;
    entry.price = 59_900.0;
    entry.amount = 0.01;
    entry.remaining = 0.01;
    entry.stop_loss = Some(59_400.0);
    held.orders.push(entry);
    let mut policy = enforced(false);
    policy.planned_stops =
        serde_json::from_value(json!({ "main": { SYMBOL: { "long": 59_400.0 } } })).unwrap();
    let mut request = opening(policy, 0.01);
    request.gate_mode = GateMode::Cap;
    request.candidate.attached_stop = Some(59_400.0);
    request.farthest_brackets.long = Some(59_180.0);
    let wire = opening_wire(&held, &request);
    assert_eq!(wire["outcome"]["nativeSize"], 0.01, "{wire}");

    // the entry's leg was tightened from 59,180; until the venue proves it replaced it, both count
    request.reservations = Some(
        serde_json::from_value(json!({
            "sends": [{
                "price": 59_900.0, "nativeSize": 0.01, "marketFilled": false,
                "sendId": "s1", "venueOrderIds": ["entry"], "clientIds": [],
                "account": "main", "symbol": SYMBOL, "side": "buy", "leg": "net",
                "bracketStop": 59_400.0, "knownBrackets": [59_180.0, 59_400.0],
                "absorbedNative": 0.0,
            }],
            "journals": [],
        }))
        .unwrap(),
    );
    let wire = opening_wire(&held, &request);
    let sent = wire["outcome"]["nativeSize"].as_f64().unwrap_or(0.0);
    assert!(sent < 0.01, "{wire}");
    assert!(wire["reservations"]["sends"].is_array(), "{wire}");
}

#[test]
fn a_stop_the_host_is_cancelling_protects_nothing() {
    let mut held = store(Some(long(0.1)));
    held.orders.push(owned_long_stop(59_400.0).0);
    let mut request = opening(enforced(false), 0.01);
    request.candidate.attached_stop = Some(59_400.0);
    assert!(
        sends(&opening_wire(&held, &request)),
        "the open stop covers the long"
    );

    // the cancel is out; the engine still lists the stop open
    let mut ghost = held.orders[0].clone();
    ghost.status = engine::OrderStatus::Canceling;
    request.in_progress_orders = vec![ghost];
    let wire = opening_wire(&held, &request);
    assert!(!sends(&wire), "{wire}");
}

#[test]
fn a_flip_gets_closing_credit_only_where_the_web_sends_reduce_only_markets() {
    let flip = |venue: &str| {
        let mut held = store(Some(long(0.1)));
        held.venue = venue.into();
        held.markets.get_mut(SYMBOL).unwrap().reduce_only_market = true;
        let mut policy = enforced(false);
        policy.planned_stops =
            serde_json::from_value(json!({ "main": { SYMBOL: { "short": 60_600.0 } } })).unwrap();
        let mut request = opening(policy, 0.25);
        request.candidate.side = OrderSide::Sell;
        request.gate_mode = GateMode::Cap;
        opening_wire(&held, &request)
    };
    let credited = |wire: &Value| {
        wire["outcome"]["sends"]
            .as_array()
            .is_some_and(|sends| sends.iter().any(|send| send["reduceOnly"] == true))
    };
    let bybit = flip("bybit");
    assert!(credited(&bybit), "{bybit}");
    // Phemex lists reduce-only markets, but the web sends none there: the whole flip is an opening
    let phemex = flip("phemex");
    assert!(sends(&phemex) && !credited(&phemex), "{phemex}");
}

#[test]
fn an_entry_whose_price_amend_is_out_is_priced_at_its_new_price() {
    let mut held = store(Some(long(0.1)));
    held.orders.push(owned_long_stop(59_400.0).0);
    let mut entry = engine::CancelOrderRef {
        id: "entry".into(),
        symbol: SYMBOL.into(),
    }
    .limit_stand_in();
    entry.side = engine::OrderSide::Buy;
    entry.price = 59_500.0;
    entry.amount = 0.03;
    entry.remaining = 0.03;
    entry.stop_loss = Some(59_400.0);
    held.orders.push(entry);
    let mut policy = enforced(false);
    policy.planned_stops =
        serde_json::from_value(json!({ "main": { SYMBOL: { "long": 59_400.0 } } })).unwrap();
    let mut request = opening(policy, 0.03);
    request.gate_mode = GateMode::Cap;
    request.candidate.attached_stop = Some(59_400.0);
    request.farthest_brackets.long = Some(59_400.0);
    let wire = opening_wire(&held, &request);
    assert_eq!(wire["outcome"]["nativeSize"], 0.03, "{wire}");

    // the entry is being moved to 59,999; the store still shows 59,500
    let mut ghost = held.orders[1].clone();
    ghost.status = engine::OrderStatus::Updating;
    ghost.price = 59_999.0;
    request.in_progress_orders = vec![ghost];
    let wire = opening_wire(&held, &request);
    let moved = wire["outcome"]["nativeSize"].as_f64().unwrap_or(0.0);
    assert!(moved < 0.03, "{wire}");

    // mid cancel-replace the venue row is gone: the host's row still holds the entry
    held.orders.truncate(1);
    let wire = opening_wire(&held, &request);
    assert_eq!(
        wire["outcome"]["nativeSize"].as_f64(),
        Some(moved),
        "{wire}"
    );
}

#[test]
fn an_opening_trigger_the_host_is_moving_is_priced_at_its_new_trigger() {
    let mut held = store(Some(long(0.1)));
    held.venue = "binance".into();
    held.orders.push(owned_long_stop(59_400.0).0);
    let mut trigger = engine::CancelOrderRef {
        id: "trigger".into(),
        symbol: SYMBOL.into(),
    }
    .limit_stand_in();
    trigger.kind = engine::OrderType::StopLoss;
    trigger.side = engine::OrderSide::Buy;
    trigger.price = 60_010.0;
    trigger.amount = 0.02;
    trigger.remaining = 0.02;
    held.orders.push(trigger);
    let mut policy = enforced(false);
    policy.planned_stops =
        serde_json::from_value(json!({ "main": { SYMBOL: { "long": 59_400.0 } } })).unwrap();
    let mut request = opening(policy, 0.02);
    request.gate_mode = GateMode::Cap;
    request.candidate.attached_stop = Some(59_400.0);
    request.farthest_brackets.long = Some(59_400.0);
    let before = opening_wire(&held, &request);
    let was = before["outcome"]["nativeSize"].as_f64().unwrap_or(0.0);

    let mut ghost = held.orders[1].clone();
    ghost.status = engine::OrderStatus::Updating;
    ghost.price = 60_400.0;
    request.in_progress_orders = vec![ghost];
    let wire = opening_wire(&held, &request);
    let moved = wire["outcome"]["nativeSize"].as_f64().unwrap_or(0.0);
    assert!(moved < was, "{was} then {wire}");
}

#[test]
fn a_host_passes_its_safe_cex_order_rows_as_they_are() {
    let request: AutoStopRequest = serde_json::from_value(json!({
        "account": "main", "symbol": SYMBOL, "side": "long", "policy": {}, "now": NOW,
        "inProgressOrders": [{
            "id": "sl", "status": "canceling", "symbol": SYMBOL, "type": "stop_market",
            "side": "sell", "price": 59_400.0, "amount": 0.0, "filled": 0.0, "remaining": 0.0,
            "reduceOnly": true, "close": true, "lastUpdate": NOW, "info": { "raw": 1 },
            "tpTriggerType": "mark", "extra": { "remainingNative": 0.1, "isFromChaser": false },
        }],
    }))
    .unwrap();
    assert_eq!(
        request.in_progress_orders[0].status,
        engine::OrderStatus::Canceling
    );
}

#[test]
fn a_protective_stop_is_priced_as_the_venue_lists_it_never_as_the_hosts_row() {
    let mut held = store(Some(long(0.1)));
    held.orders.push(owned_long_stop(58_000.0).0);
    let mut request = opening(enforced(false), 0.05);
    request.candidate.attached_stop = Some(59_900.0);
    let wire = opening_wire(&held, &request);
    assert!(
        !sends(&wire),
        "the venue's 58,000 stop leaves no room: {wire}"
    );

    // the host's row says 59,900, with no amend record: the venue's row still decides
    let mut ghost = held.orders[0].clone();
    ghost.status = engine::OrderStatus::Updating;
    ghost.price = 59_900.0;
    request.in_progress_orders = vec![ghost.clone()];
    let wire = opening_wire(&held, &request);
    assert!(!sends(&wire), "{wire}");

    // with no venue row, the host's row protects nothing
    held.orders.clear();
    ghost.status = engine::OrderStatus::Open;
    request.in_progress_orders = vec![ghost.clone()];
    request.candidate.legs[0].native_size = 0.01;
    let wire = opening_wire(&held, &request);
    assert!(!sends(&wire), "{wire}");

    // nor does another market's venue row that shares its id (TS resolves on the symbol's rows)
    let mut elsewhere = ghost;
    elsewhere.symbol = "BTCUSDC".into();
    elsewhere.price = 59_400.0;
    held.orders = vec![elsewhere];
    let wire = opening_wire(&held, &request);
    assert!(!sends(&wire), "{wire}");

    // nor another market's amend record under its id, even while the list is incomplete
    held.orders.clear();
    held.loaded.as_mut().unwrap().orders = false;
    request.stop_terms = vec![
        serde_json::from_value(json!({
            "id": "sl", "symbol": "BTCUSDC", "price": 59_400.0, "nativeSize": 0.1, "whole": true,
        }))
        .unwrap(),
    ];
    let wire = opening_wire(&held, &request);
    assert!(!sends(&wire), "{wire}");
}

fn planned_price(store: &AlgoStore, request: &AutoStopRequest) -> AutoStopOrRefused {
    match plan_auto_stop(
        &mut RiskSession::default(),
        store,
        &StoreExtras::default(),
        request,
    ) {
        AutoStopAnswer::Plan { result, .. } => result,
        other => panic!("the side is planned: {other:?}"),
    }
}

#[test]
fn a_traders_entry_with_its_stop_on_a_child_row_keeps_its_stop_out_of_auto_sls_hands() {
    let mut held = store(Some(long(0.05)));
    let (mut sl, owned) = owned_long_stop(59_500.0);
    sl.amount = 0.0;
    held.orders.push(sl);
    let mut entry = engine::CancelOrderRef {
        id: "entry".into(),
        symbol: SYMBOL.into(),
    }
    .limit_stand_in();
    entry.side = engine::OrderSide::Buy;
    entry.price = 59_900.0;
    entry.amount = 0.05;
    entry.remaining = 0.05;
    let mut leg = entry.clone();
    leg.id = "entry__stop_loss".into();
    leg.parent_id = Some("entry".into());
    leg.kind = engine::OrderType::StopLoss;
    leg.side = engine::OrderSide::Sell;
    leg.price = 58_500.0;
    held.orders.push(entry.clone());
    held.orders.push(leg);
    let mut policy = enforced(true);
    policy.owned = owned;
    let request = auto_stop(policy.clone());
    let child = planned_price(&held, &request);

    // the same entry with the stop on its own row is the trader's: the core leaves it be
    held.orders.truncate(2);
    held.orders[1].stop_loss = Some(58_500.0);
    let parent = planned_price(&held, &request);
    assert!(!matches!(parent, AutoStopOrRefused::Price(_)), "{parent:?}");
    assert_eq!(child, parent);
}

#[test]
fn a_side_whose_venue_entry_is_mid_replace_keeps_its_frozen_record() {
    let mut flat = store(None);
    flat.venue = "hyperliquid".into();
    let mut entry = engine::CancelOrderRef {
        id: "entry".into(),
        symbol: SYMBOL.into(),
    }
    .limit_stand_in();
    entry.side = engine::OrderSide::Buy;
    entry.price = 59_900.0;
    entry.amount = 0.1;
    entry.remaining = 0.1;
    let mut ghost = entry.clone();
    ghost.status = engine::OrderStatus::Updating;
    let mut request = auto_stop(enforced(true));
    request.in_progress_orders = vec![ghost];
    let record = json!({
        "value": 200.0,
        "from": { "kind": "percentOfAdjustedBalance", "value": 1 },
        "resting": true,
    });
    request.policy.frozen = json!({ "main": { SYMBOL: { "long": record.clone() } } });
    // the venue row is gone mid cancel-replace; the host's row still holds the entry (TEAL-633)
    assert_eq!(
        planned_frozen(&mut RiskSession::default(), &flat, &request),
        record
    );

    request.in_progress_orders.clear();
    assert!(
        planned_frozen(&mut RiskSession::default(), &flat, &request).is_null(),
        "with no entry anywhere the record clears"
    );
}

/// The long's frozen max loss after planning `request`.
fn planned_frozen(
    session: &mut RiskSession,
    store: &AlgoStore,
    request: &AutoStopRequest,
) -> Value {
    match plan_auto_stop(session, store, &StoreExtras::default(), request) {
        AutoStopAnswer::Plan { frozen, .. } => frozen["main"][SYMBOL]["long"].clone(),
        other => panic!("the side is planned: {other:?}"),
    }
}

fn open_record() -> Value {
    json!({ "main": { SYMBOL: { "long": {
        "value": 50.0,
        "from": { "kind": "percentOfAdjustedBalance", "value": 1 },
        "currency": "USDT",
    } } } })
}

#[test]
fn a_trade_seen_to_close_ends_its_frozen_max_loss_while_the_settings_still_carry_it() {
    let mut session = RiskSession::default();
    let mut request = auto_stop(enforced(true));
    request.policy.frozen = open_record();
    let held = store(Some(long(0.1)));
    assert!(planned_frozen(&mut session, &held, &request).is_object());
    for at in [NOW + 1_000.0, NOW + 2_000.0] {
        request.now = at;
        assert!(planned_frozen(&mut session, &store(None), &request).is_null());
    }
}

#[test]
fn a_trade_never_seen_ends_only_on_a_later_complete_list() {
    let flat = store(None);
    let mut session = RiskSession::default();
    let mut request = auto_stop(enforced(true));
    request.policy.frozen = open_record();
    request.private_live = true;
    assert!(planned_frozen(&mut session, &flat, &request).is_object());
    request.now = NOW + 3_000.0;
    assert!(planned_frozen(&mut session, &flat, &request).is_object());
    request.positions_requested_at = Some(NOW + 1_000.0);
    assert!(planned_frozen(&mut session, &flat, &request).is_null());
}

#[test]
fn an_out_of_date_positions_list_loosens_no_stop() {
    let mut held = store(Some(long(0.1)));
    let plan = |held: &AlgoStore| match plan_auto_stop(
        &mut RiskSession::default(),
        held,
        &StoreExtras::default(),
        &auto_stop(enforced(true)),
    ) {
        AutoStopAnswer::Plan {
            open,
            shown,
            loosens_none,
            ..
        } => (open, shown, loosens_none),
        other => panic!("the long is planned: {other:?}"),
    };
    assert_eq!(plan(&held), (Some(true), true, false));
    held.loaded.as_mut().unwrap().positions_stale = true;
    assert_eq!(plan(&held), (None, true, true));
}

#[test]
fn a_side_whose_balance_is_unread_is_not_planned() {
    let mut held = store(Some(long(0.1)));
    held.loaded.as_mut().unwrap().balance = false;
    assert_eq!(
        plan_auto_stop(
            &mut RiskSession::default(),
            &held,
            &StoreExtras::default(),
            &auto_stop(enforced(true))
        ),
        AutoStopAnswer::NotPlanned
    );
}

/// The host's row of `sl` while its amend from 59,800 to 59,900 is unsettled, as the web sends it.
fn amending_stop_row() -> Value {
    json!({
        "id": "sl", "status": "updating", "symbol": SYMBOL, "type": "stop_market", "side": "sell",
        "price": 59_900.0, "amount": 0.0, "filled": 0.0, "remaining": 0.0,
        "reduceOnly": true, "close": true, "lastUpdate": NOW,
        "extra": { "stopScope": "position" },
    })
}

fn amending_stop_terms() -> Value {
    json!([{ "id": "sl", "symbol": SYMBOL, "price": 59_800.0, "nativeSize": 0.0, "whole": true }])
}

#[test]
fn auto_sl_moves_the_stop_it_owns_while_the_order_list_misses_it() {
    let mut held = store(Some(long(0.1)));
    let (mut sl, owned) = owned_long_stop(59_800.0);
    sl.amount = 0.0;
    sl.remaining = 0.0;
    held.orders.push(sl);
    let mut policy = enforced(true);
    policy.owned = owned;
    let listed = planned_price(&held, &auto_stop(policy.clone()));

    // a partial refresh drops `sl`; the host's row and its amend record still hold it
    held.orders.clear();
    held.loaded.as_mut().unwrap().orders = false;
    let mut request = auto_stop(policy);
    request.in_progress_orders = vec![serde_json::from_value(amending_stop_row()).unwrap()];
    request.stop_terms = serde_json::from_value(amending_stop_terms()).unwrap();
    assert_eq!(planned_price(&held, &request), listed);
}

#[test]
fn a_hosts_position_stop_keeps_its_scope_when_the_venue_row_is_missing() {
    let mut flat = store(None);
    flat.loaded.as_mut().unwrap().orders = false;
    let request: OpeningRequest = serde_json::from_value(json!({
        "account": "main", "symbol": SYMBOL, "policy": {},
        "candidate": { "side": "buy", "legs": [{ "price": 60_000.0, "nativeSize": 0.1, "marketFilled": true }] },
        "gateMode": "refuse", "now": NOW,
        "inProgressOrders": [amending_stop_row()],
        "stopTerms": amending_stop_terms(),
    }))
    .unwrap();
    let request = OpeningRequest {
        policy: enforced(false),
        ..request
    };
    // a position stop with no position covers nothing: the opening has no stop
    let wire = opening_wire(&flat, &request);
    assert!(!sends(&wire), "{wire}");
}

/// An untagged reduce-only sell stop at `price` covering the whole long: the trader's own.
fn traders_whole_stop(id: &str, price: f64) -> engine::Order {
    let (mut stop, _) = owned_long_stop(price);
    stop.id = id.into();
    stop.amount = 0.0;
    stop.remaining = 0.0;
    stop.close = None;
    stop
}

#[test]
fn an_opening_beside_the_traders_full_slot_stop_is_priced_with_it() {
    let mut held = store(Some(long(0.1)));
    held.venue = "bitunix".into();
    held.orders.push(traders_whole_stop("sl", 59_200.0));
    let mut policy = enforced(true);
    policy.owned = json!({ "fresh": true });
    let mut request = opening(policy, 0.05);
    request.gate_mode = GateMode::Cap;
    let wire = opening_wire(&held, &request);
    let sent = wire["outcome"]["nativeSize"].as_f64().unwrap_or(0.0);
    assert!(sent <= 0.019 + 1e-9, "{wire}");
}

#[test]
fn an_unshown_sent_stop_stops_matching_the_traders_stop_after_its_wait() {
    let mut held = store(Some(long(0.1)));
    held.venue = "woofi".into();
    held.orders.push(traders_whole_stop("sl", 59_800.0));
    let mut policy = enforced(true);
    let at = NOW - 60_000.0;
    policy.owned = json!({ "fresh": true, "legs": { "main": {
        format!("{SYMBOL}|long|59800"): at,
        format!("{SYMBOL}|long|sent|59800"): at,
    } } });
    let AutoStopAnswer::Plan { whole_stop_id, .. } = plan_auto_stop(
        &mut RiskSession::default(),
        &held,
        &StoreExtras::default(),
        &auto_stop(policy),
    ) else {
        panic!("the long is planned");
    };
    assert_eq!(whole_stop_id, None);
}

#[test]
fn a_stop_the_trader_took_under_one_name_stays_theirs_under_its_paired_name() {
    let mut held = store(Some(long(0.1)));
    held.venue = "bitunix".into();
    held.orders
        .push(traders_whole_stop("100__200__sl", 59_800.0));
    let mut policy = enforced(true);
    policy.owned = json!({
        "fresh": true,
        "ids": { "main": { "100__200__sl": NOW - 60_000.0, "100": NOW - 60_000.0 } },
        "disowned": { "main": { "100": NOW - 10_000.0 } },
    });
    let AutoStopAnswer::Plan { whole_stop_id, .. } = plan_auto_stop(
        &mut RiskSession::default(),
        &held,
        &StoreExtras::default(),
        &auto_stop(policy),
    ) else {
        panic!("the long is planned");
    };
    assert_eq!(whole_stop_id, None);
}

#[test]
fn the_ownership_a_plan_records_carries_to_the_next_plan() {
    let mut held = store(Some(long(0.1)));
    let mut first = auto_stop(enforced(true));
    let AutoStopAnswer::Plan { frozen, owned, .. } = plan_auto_stop(
        &mut RiskSession::default(),
        &held,
        &StoreExtras::default(),
        &first,
    ) else {
        panic!("the long is planned");
    };

    // a minute later the trader places their own whole stop at the venue
    let mut manual = traders_whole_stop("manual", 59_800.0);
    manual.extra = Some(engine::OrderExtra {
        stop_scope: Some(engine::StopScope::Position),
        ..engine::OrderExtra::default()
    });
    held.orders.push(manual);
    first.now = NOW + 60_000.0;
    first.policy.frozen = frozen;
    first.policy.owned = owned;
    let AutoStopAnswer::Plan { whole_stop_id, .. } = plan_auto_stop(
        &mut RiskSession::default(),
        &held,
        &StoreExtras::default(),
        &first,
    ) else {
        panic!("the long is planned");
    };
    assert_eq!(whole_stop_id, None, "the trader's stop is theirs");
}

#[test]
fn a_session_remembers_an_own_entrys_stop_trigger_across_calls() {
    let scoped = |mut order: engine::Order, price: Option<f64>| {
        order.extra = Some(engine::OrderExtra {
            stop_scope: Some(engine::StopScope::Position),
            conditional_order_price: price,
            ..engine::OrderExtra::default()
        });
        order
    };
    let mut held = store(Some(long(0.1)));
    held.orders
        .push(scoped(traders_whole_stop("full", 59_400.0), None));
    let mut entry = engine::CancelOrderRef {
        id: "entry".into(),
        symbol: SYMBOL.into(),
    }
    .limit_stand_in();
    entry.side = engine::OrderSide::Buy;
    entry.price = 59_900.0;
    entry.amount = 0.01;
    entry.remaining = 0.01;
    let mut leg = entry.clone();
    leg.id = "entry__stop_loss".into();
    leg.parent_id = Some("entry".into());
    leg.kind = engine::OrderType::StopLoss;
    leg.side = engine::OrderSide::Sell;
    leg.price = 59_800.0;
    held.orders.push(entry);
    held.orders.push(leg);
    let mut policy = enforced(true);
    policy.owned = json!({
        "fresh": true,
        "ids": { "main": { "full": NOW - 60_000.0 } },
        "entries": { "main": { "entry": NOW - 60_000.0 } },
    });

    let mut session = RiskSession::default();
    let mut plan = auto_stop(policy.clone());
    let AutoStopAnswer::Plan { frozen, owned, .. } =
        plan_auto_stop(&mut session, &held, &StoreExtras::default(), &plan)
    else {
        panic!("the long is planned");
    };

    // a minute later the entry filled: its leg became an untagged position stop-limit
    held.orders.truncate(1);
    let mut partial = scoped(traders_whole_stop("partial", 59_800.0), Some(59_799.0));
    partial.amount = 0.05;
    partial.remaining = 0.05;
    held.orders.push(partial);
    plan.now = NOW + 60_000.0;
    plan.policy.frozen = frozen;
    plan.policy.owned = owned;
    let AutoStopAnswer::Plan {
        result,
        frozen,
        owned,
        ..
    } = plan_auto_stop(&mut session, &held, &StoreExtras::default(), &plan)
    else {
        panic!("the long is planned");
    };
    assert!(!matches!(result, AutoStopOrRefused::Price(_)), "{result:?}");

    let mut request = opening(policy, 0.01);
    request.now = NOW + 60_000.0;
    request.gate_mode = GateMode::Cap;
    request.policy.frozen = frozen;
    request.policy.owned = owned;
    let wire = serde_json::to_value(decide_opening(
        &mut session,
        &held,
        &StoreExtras::default(),
        &request,
    ))
    .unwrap();
    assert!(!sends(&wire), "{wire}");
}

#[test]
fn a_new_owner_lifetime_forgets_the_sessions_memory() {
    let mut held = store(Some(long(0.1)));
    let mut entry = engine::CancelOrderRef {
        id: "entry".into(),
        symbol: SYMBOL.into(),
    }
    .limit_stand_in();
    entry.side = engine::OrderSide::Buy;
    entry.price = 59_900.0;
    entry.amount = 0.01;
    entry.remaining = 0.01;
    let mut leg = entry.clone();
    leg.id = "entry__stop_loss".into();
    leg.parent_id = Some("entry".into());
    leg.kind = engine::OrderType::StopLoss;
    leg.side = engine::OrderSide::Sell;
    leg.price = 59_800.0;
    let mut policy = enforced(true);
    policy.owned = json!({ "fresh": true, "entries": { "main": { "entry": NOW - 60_000.0 } } });
    let mut session = RiskSession::default();
    let mut plan = auto_stop(policy);
    let mut remembers = |lifetime: u64, held: &AlgoStore| {
        plan.owner_lifetime = Some(lifetime);
        plan_auto_stop(&mut session, held, &StoreExtras::default(), &plan);
        session.state.as_ref().unwrap().remembers_own_leg_triggers()
    };
    held.orders = vec![entry, leg];
    assert!(remembers(1, &held));
    assert!(remembers(1, &held), "the same lifetime keeps it");
    // a sign-out and back as the same user is a new lifetime: account names repeat across logins
    let flat = store(Some(long(0.1)));
    assert!(!remembers(2, &flat));
}

#[test]
fn a_stop_the_venue_lists_twice_counts_once() {
    let mut held = store(Some(long(0.1)));
    let (mut sl, _) = owned_long_stop(59_400.0);
    sl.amount = 0.06;
    sl.remaining = 0.06;
    sl.close = Some(false);
    held.orders = vec![sl.clone(), sl];
    let wire = opening_wire(&held, &opening(enforced(false), 0.01));
    assert!(!sends(&wire), "{wire}");
}

#[test]
fn an_amend_record_protects_nothing_once_a_complete_list_drops_its_stop() {
    let mut held = store(Some(long(0.1)));
    let mut ghost = owned_long_stop(59_500.0).0;
    ghost.status = engine::OrderStatus::Updating;
    let mut request = opening(enforced(false), 0.01);
    request.in_progress_orders = vec![ghost];
    request.stop_terms = vec![
        serde_json::from_value(json!({
            "id": "sl", "symbol": SYMBOL, "price": 59_400.0, "nativeSize": 0.1, "whole": true,
        }))
        .unwrap(),
    ];
    let wire = opening_wire(&held, &request);
    assert!(!sends(&wire), "{wire}");

    // an incomplete list may still hold it: the record prices it
    held.loaded.as_mut().unwrap().orders = false;
    let wire = opening_wire(&held, &request);
    assert!(sends(&wire), "{wire}");
}

#[test]
fn a_cancelled_parent_never_hides_its_open_child() {
    let mut held = store(Some(long(0.1)));
    held.venue = "bingx".into();
    let row = |id: &str| {
        engine::CancelOrderRef {
            id: id.into(),
            symbol: SYMBOL.into(),
        }
        .limit_stand_in()
    };
    let mut parent = row("101");
    parent.status = engine::OrderStatus::Canceled;
    parent.side = engine::OrderSide::Sell;
    parent.price = 60_100.0;
    parent.amount = 0.1;
    parent.remaining = 0.1;
    let mut child = row("102");
    child.kind = engine::OrderType::StopLoss;
    child.side = engine::OrderSide::Buy;
    child.price = 60_400.0;
    child.amount = 0.1;
    child.remaining = 0.1;
    child.close = Some(false);
    child.parent_id = Some("101".into());
    held.orders = vec![owned_long_stop(59_400.0).0, parent, child];
    let wire = opening_wire(&held, &opening(enforced(false), 0.01));
    assert!(!sends(&wire), "{wire}");
}

#[test]
fn a_candidate_cannot_name_the_hedge_leg_it_closes() {
    let mut position = long(0.1);
    position.position_mode = Some(engine::PositionMode::Hedged);
    let mut held = store(Some(position));
    held.venue = "binance".into();
    let mut request = opening(enforced(false), 1.0);
    request.candidate.side = OrderSide::Sell;
    request.candidate.position_side = Some(PositionSide::Long);
    let wire = opening_wire(&held, &request);
    assert!(!sends(&wire), "{wire}");
}

#[test]
fn a_stop_the_host_shows_open_is_priced_from_its_venue_row_while_that_row_reads_creating() {
    let mut held = store(Some(long(0.1)));
    held.venue = "hyperliquid".into();
    let mut whole = owned_long_stop(59_400.0).0;
    whole.id = "101".into();
    whole.amount = 0.0;
    whole.remaining = 0.0;
    let mut farther = owned_long_stop(58_000.0).0;
    farther.id = "102".into();
    farther.close = Some(false);
    let mut acknowledged = farther.clone();
    farther.status = engine::OrderStatus::Creating;
    held.orders = vec![whole, farther];
    let mut request = opening(enforced(false), 0.01);
    request.candidate = serde_json::from_value(json!({
        "side": "buy",
        "legs": [{ "price": 59_990.0, "nativeSize": 0.01, "marketFilled": false }],
    }))
    .unwrap();
    acknowledged.status = engine::OrderStatus::Open;
    request.in_progress_orders = vec![acknowledged];
    let wire = opening_wire(&held, &request);
    assert!(!sends(&wire), "{wire}");
}

/// The page's one ownership reader as a host runs it for every engine.
#[derive(Default)]
struct HostReader {
    reader: OwnershipReader,
    started: Option<f64>,
}

impl HostReader {
    fn start(&mut self, now: f64) {
        self.reader.attempt_at = Some(now);
        self.reader.in_flight = true;
        self.started = Some(now);
    }

    fn succeed(&mut self, record: Option<Value>) {
        let at = self.started.take().expect("a read is out");
        self.reader.in_flight = false;
        self.reader.folded_started_at =
            Some(self.reader.folded_started_at.map_or(at, |was| was.max(at)));
        if record.is_some() {
            self.reader.record = record;
        }
    }

    fn fail(&mut self) {
        self.started = None;
        self.reader.in_flight = false;
    }

    /// Plans `plan` at `now` with the page's reader, writes the records back, starts a read when
    /// one is due; answers the whole stop and whether a read was due.
    fn plan(
        &mut self,
        session: &mut RiskSession,
        plan: &mut AutoStopRequest,
        held: &AlgoStore,
        now: f64,
    ) -> (Option<String>, bool) {
        plan.now = now;
        plan.ownership_reader = Some(self.reader.clone());
        let AutoStopAnswer::Plan {
            frozen,
            owned,
            whole_stop_id,
            ownership_read_due,
            ..
        } = plan_auto_stop(session, held, &StoreExtras::default(), plan)
        else {
            panic!("the long is planned");
        };
        plan.policy.frozen = frozen;
        plan.policy.owned = owned;
        if ownership_read_due {
            self.start(now);
        }
        (whole_stop_id, ownership_read_due)
    }
}

/// The Bitunix Full slot: 201's owner is unknown and the record names an old trigger at 59,800.
fn an_unknown_full_slot_stop() -> (AlgoStore, AutoStopRequest) {
    let mut held = store(Some(long(0.1)));
    held.venue = "bitunix".into();
    let mut unknown = traders_whole_stop("201", 59_600.0);
    unknown.last_update = NOW - 60_000.0;
    held.orders = vec![unknown];
    let mut policy = enforced(true);
    policy.owned = json!({
        "fresh": true,
        "legs": { "main": { format!("{SYMBOL}|long|59800"): NOW - 120_000.0 } },
    });
    (held, auto_stop(policy))
}

/// The trader replaces 201 with their own Full stop at the trigger the record named.
fn the_trader_replaces_it(held: &mut AlgoStore, at: f64) {
    let mut replaced = traders_whole_stop("202", 59_800.0);
    replaced.last_update = at;
    held.orders = vec![replaced];
}

#[test]
fn a_read_the_host_runs_settles_ownership_before_the_give_up() {
    for record in [true, false] {
        let (mut held, mut plan) = an_unknown_full_slot_stop();
        let mut host = HostReader::default();
        let mut session = RiskSession::default();
        let (_, due) = host.plan(&mut session, &mut plan, &held, NOW);
        assert!(due, "201's owner is due a read");
        let (_, due) = host.plan(&mut session, &mut plan, &held, NOW + 500.0);
        assert!(!due, "the read is out");
        // a successful read settles whether or not a record is stored
        host.succeed(record.then(|| plan.policy.owned.clone()));
        host.plan(&mut session, &mut plan, &held, NOW + 1_000.0);
        the_trader_replaces_it(&mut held, NOW + 2_000.0);
        let (whole, _) = host.plan(&mut session, &mut plan, &held, NOW + 2_000.0);
        assert_eq!(whole, None, "202 is the trader's (record stored: {record})");
    }
}

#[test]
fn the_pages_read_settles_an_engine_made_after_it() {
    let (mut held, mut plan) = an_unknown_full_slot_stop();
    let mut host = HostReader::default();
    // another account's engine read the record at NOW
    host.start(NOW);
    host.succeed(None);
    let mut session = RiskSession::default();
    let (_, due) = host.plan(&mut session, &mut plan, &held, NOW + 1_000.0);
    assert!(!due, "the page's read already covers 201");
    the_trader_replaces_it(&mut held, NOW + 2_000.0);
    let (whole, _) = host.plan(&mut session, &mut plan, &held, NOW + 2_000.0);
    assert_eq!(whole, None, "202 is the trader's");
}

#[test]
fn a_failed_page_read_is_retried_on_the_pages_clock() {
    let (mut held, mut plan) = an_unknown_full_slot_stop();
    let mut host = HostReader::default();
    // another account's engine started the page's read at NOW, and it failed
    host.start(NOW);
    let mut session = RiskSession::default();
    let (_, due) = host.plan(&mut session, &mut plan, &held, NOW + 3_000.0);
    assert!(!due, "the page's read is out");
    host.fail();
    let (_, due) = host.plan(&mut session, &mut plan, &held, NOW + 4_000.0);
    assert!(!due, "a retry waits for the page's interval");
    let (_, due) = host.plan(&mut session, &mut plan, &held, NOW + 10_000.0);
    assert!(due, "the page retries on its own clock");
    host.succeed(None);
    host.plan(&mut session, &mut plan, &held, NOW + 10_500.0);
    the_trader_replaces_it(&mut held, NOW + 11_000.0);
    let (whole, _) = host.plan(&mut session, &mut plan, &held, NOW + 11_000.0);
    assert_eq!(whole, None, "202 is the trader's");
}

#[test]
fn an_older_server_record_never_overrides_the_settings_record() {
    let mut held = store(Some(long(0.1)));
    held.venue = "bitunix".into();
    held.orders = vec![traders_whole_stop("202", 59_800.0)];
    let mut policy = enforced(true);
    policy.owned = json!({
        "fresh": true,
        "ids": { "main": { "202": NOW - 60_000.0 } },
        "disowned": { "main": { "202": NOW - 10_000.0 } },
    });
    let mut plan = auto_stop(policy);
    let mut host = HostReader::default();
    let mut session = RiskSession::default();
    let (whole, _) = host.plan(&mut session, &mut plan, &held, NOW);
    assert_eq!(whole, None, "the trader took 202 back");

    // a read begun before the trader took it back returns the older record
    host.start(NOW - 20_000.0);
    host.succeed(Some(
        json!({ "fresh": true, "ids": { "main": { "202": NOW - 60_000.0 } } }),
    ));
    let (whole, _) = host.plan(&mut session, &mut plan, &held, NOW + 1_000.0);
    assert_eq!(whole, None, "202 stays the trader's");
}
