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
    }
}

#[test]
fn a_market_the_store_does_not_list_has_no_answer() {
    let empty = AlgoStore::default();
    let extras = StoreExtras::default();
    assert_eq!(
        decide_opening(&empty, &extras, &opening(enforced(true), 0.1)),
        OpeningAnswer::NoMarket
    );
    assert_eq!(
        plan_auto_stop(&empty, &extras, &auto_stop(enforced(true))),
        AutoStopAnswer::NoMarket
    );
}

#[test]
fn an_account_the_policy_leaves_off_sends_the_order_as_it_is() {
    let answer = decide_opening(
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

    // a held side whose stop is not placed yet refuses an add, naming why
    let held = store(Some(long(0.1)));
    let answer = decide_opening(
        &held,
        &StoreExtras::default(),
        &opening(enforced(true), 0.01),
    );
    let wire = serde_json::to_value(&answer).unwrap();
    assert_eq!(wire["outcome"]["send"], false, "{wire}");
    assert_eq!(
        wire["worded"]["key"], "trade.enforced-risk-runtime-auto-no-stop-yet",
        "{wire}"
    );

    let AutoStopAnswer::Plan {
        result,
        open,
        frozen,
        ..
    } = plan_auto_stop(&held, &StoreExtras::default(), &auto_stop(enforced(true)))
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
    let with_eth = plan_auto_stop(&both, &StoreExtras::default(), &auto_stop(enforced(true)));
    assert!(matches!(alone, AutoStopAnswer::Plan { .. }), "{alone:?}");
    assert_eq!(with_eth, alone);
}

#[test]
fn a_send_the_store_does_not_show_yet_counts_against_the_opening() {
    // a stopped 0.01 BTC long risks 10 USDT of the 100 USDT budget
    let mut alone = opening(enforced(false), 0.01);
    alone.candidate.attached_stop = Some(59_000.0);
    let answer = serde_json::to_value(decide_opening(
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
