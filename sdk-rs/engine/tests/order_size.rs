//! TEAL-1400: an order sized in coins or dollars is read, turned into the venue's units once and
//! refused whole when it can't be sent as entered. `amount` keeps its meaning beside it.
use safe_cex_engine::command::decode_command;
use safe_cex_engine::model::{
    Limits, Market, MinMax, OrderType, Position, PositionSide, Precision,
};
use safe_cex_engine::order_minimum::{
    OrderMinimum, PlacementRefusal, SizeRules, placement_refusal,
};
use safe_cex_engine::order_size::{OrderSize, Rules, SentSize};
use safe_cex_engine::store::Store;
use safe_cex_engine::{Command, QuantityUnits, VenueError};

fn market(contract_size: Option<f64>, inverse: bool, step: f64, min: f64) -> Market {
    serde_json::from_value(serde_json::json!({
        "id": "BTC", "symbol": "BTCUSDT", "base": "BTC", "quote": if inverse { "USD" } else { "USDT" },
        "active": true, "precision": Precision { amount: step, price: 0.1 },
        "limits": Limits {
            amount: MinMax { min, max: 1e9 }, leverage: MinMax { min: 1.0, max: 100.0 }, price: None,
        },
        "contractSize": contract_size, "isInverse": inverse,
    }))
    .unwrap()
}

fn store(market: Market) -> Store {
    let mut store = Store::default();
    store.set_markets(vec![market]);
    store
}

fn place(rows: &str) -> Command {
    decode_command(&format!(
        r#"{{"op":"placeOrders","command":7,"orders":[{rows}]}}"#
    ))
    .unwrap()
}

const SIZES: SizeRules<'static> = SizeRules {
    rounds_down: true,
    sizeless_close: false,
    close_stops_ignore_size: false,
    in_coins: &[],
    venue: Some("OKX"),
};

type Resolved = Result<(Vec<f64>, Vec<SentSize>), VenueError>;

fn resolve_as(store: &Store, units: QuantityUnits, rows: &str) -> Resolved {
    let Command::PlaceSizedOrders { command: 7, orders } = place(rows) else {
        panic!("not sized: {rows}")
    };
    let rules = Rules {
        minimum: &|market: &Market, _: OrderType| OrderMinimum::of_market(market),
        sizes: SIZES,
        quantity_units: units as u32,
    };
    let (orders, told) = rules.resolve(store, orders)?;
    Ok((orders.iter().map(|order| order.amount).collect(), told))
}

fn resolve(store: &Store, rows: &str) -> Resolved {
    resolve_as(store, QuantityUnits::ContractCount, rows)
}

fn row(kind: &str, side: &str, size: &str, more: &str) -> String {
    format!(
        r#"{{"symbol":"BTCUSDT","type":"{kind}","side":"{side}","price":90,"size":{size}{more}}}"#
    )
}

fn limit(size: &str) -> String {
    row("limit", "buy", size, "")
}

fn reason(resolved: Resolved) -> String {
    let error = resolved.unwrap_err();
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
    error.message.to_string()
}

fn position(side: PositionSide, contracts: f64, notional: f64) -> Position {
    Position {
        id: format!("{side:?}"),
        symbol: "BTCUSDT".into(),
        side,
        entry_price: 100.0,
        notional,
        leverage: 1.0,
        margin_type: None,
        position_mode: None,
        unrealized_pnl: 0.0,
        realized_pnl: None,
        contracts,
        liquidation_price: 0.0,
        margin_size: None,
        last_update: None,
    }
}

#[test]
fn an_order_without_a_size_is_read_as_before() {
    let plain = r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":2,"price":90}"#;
    let Command::PlaceOrders { orders, .. } = place(plain) else {
        panic!("a plain order")
    };
    assert_eq!(orders[0].amount, 2.0);
    for (order, wanted) in [
        (
            r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","price":90}"#,
            "missing field `amount`",
        ),
        (
            r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":2,"size":{"unit":"base","value":1}}"#,
            "an order takes a size or an amount, not both",
        ),
        (
            r#"{"symbol":"BTCUSDT","size":{"unit":"base","value":1},"type":"limit","side":"buy","amount":0}"#,
            "an order takes a size or an amount, not both",
        ),
        (
            r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","price":90,"size":null}"#,
            "missing field `amount`",
        ),
        (
            r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":null,"size":{"unit":"base","value":1}}"#,
            "duplicate field `amount`",
        ),
        (
            r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","size":{"unit":"base","value":1},"size":{"unit":"base","value":2}}"#,
            "duplicate field `size`",
        ),
        (r#"[{"unit":"base","value":1},null,"size"]"#, ""),
    ] {
        let json = format!(r#"{{"op":"placeOrders","command":7,"orders":[{order}]}}"#);
        let error = decode_command(&json).unwrap_err().to_string();
        assert!(error.contains(wanted), "{error}");
    }
}

#[test]
fn a_size_names_its_unit_exactly() {
    for bad in [
        r#"{"unit":"contracts","value":1}"#,
        r#"{"unit":"base"}"#,
        r#"{"unit":"position","value":1}"#,
        r#"{"unit":"base","value":1,"amount":1}"#,
        r#"{"value":1}"#,
        "1",
        "null",
    ] {
        let json = format!(
            r#"{{"op":"placeOrders","command":7,"orders":[{}]}}"#,
            limit(bad)
        );
        assert!(decode_command(&json).is_err(), "{bad}");
    }
}

#[test]
fn coins_become_contracts_rounded_down() {
    let store = store(market(Some(0.01), false, 0.1, 0.1));
    for (value, amount, sent) in [
        (0.5, 50.0, 0.5),
        (0.0199, 1.9, 0.019),
        (12.3456, 1234.5, 12.345),
        (0.001, 0.1, 0.001),
    ] {
        let size = format!(r#"{{"unit":"base","value":{value}}}"#);
        let (amounts, told) = resolve(&store, &limit(&size)).unwrap();
        assert_eq!(amounts, [amount], "{value}");
        assert_eq!(
            told,
            [SentSize {
                index: 0,
                symbol: "BTCUSDT".into(),
                unit: "base",
                entered: Some(value),
                sent,
            }]
        );
    }
}

#[test]
fn an_inverse_market_takes_dollars_and_only_dollars() {
    let store = store(market(Some(100.0), true, 1.0, 1.0));
    let (amounts, told) = resolve(&store, &limit(r#"{"unit":"quote","value":550}"#)).unwrap();
    assert_eq!(
        (amounts, told[0].unit, told[0].sent),
        (vec![5.0], "quote", 500.0)
    );
    let refused = reason(resolve(&store, &limit(r#"{"unit":"base","value":1}"#)));
    assert_eq!(refused, "BTCUSDT is sized in USD.");
}

#[test]
fn a_linear_market_takes_no_dollars() {
    let store = store(market(Some(0.01), false, 1.0, 1.0));
    let refused = reason(resolve(&store, &limit(r#"{"unit":"quote","value":500}"#)));
    assert_eq!(refused, "BTCUSDT is sized in BTC.");
}

/// What the engine's one check of placements says about `rows`.
fn refused(store: &Store, rows: &str) -> Option<PlacementRefusal> {
    let Command::PlaceSizedOrders { orders, .. } = place(rows) else {
        panic!("not sized: {rows}")
    };
    let rules = Rules {
        minimum: &|market: &Market, _: OrderType| OrderMinimum::of_market(market),
        sizes: SIZES,
        quantity_units: QuantityUnits::ContractCount as u32,
    };
    let sized: Vec<usize> = (orders.iter().enumerate())
        .filter_map(|(index, order)| order.size.map(|_| index))
        .collect();
    let (orders, _) = rules.resolve(store, orders).unwrap();
    let sizes = SizeRules {
        in_coins: &sized,
        ..SIZES
    };
    let minimum = |market: &Market, _| OrderMinimum::of_market(market);
    placement_refusal(store, &orders, minimum, &sizes)
}

#[test]
fn a_size_below_the_smallest_order_is_refused_in_coins_with_its_whole_batch() {
    let store = store(market(Some(0.01), false, 1.0, 2.0));
    let small = limit(r#"{"unit":"base","value":0.015}"#);
    let whole = |reason: &str| Some(PlacementRefusal::Whole(reason.to_owned()));
    assert_eq!(resolve(&store, &small).unwrap(), (vec![1.5], vec![]));
    assert_eq!(
        refused(&store, &small),
        whole("Order size 0.015 BTC is below OKX's minimum of 0.02 BTC.")
    );
    let good = limit(r#"{"unit":"base","value":1}"#);
    assert_eq!(refused(&store, &good), None);
    assert_eq!(
        refused(&store, &format!("{good},{small}")),
        whole(
            "Order size 0.015 BTC is below OKX's minimum of 0.02 BTC. That is the BTCUSDT order, \
             so none of the 2 orders were sent. Use fewer orders or a larger total."
        )
    );
    // Each row keeps the unit it came in.
    let plain = r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1.5,"price":90}"#;
    for (rows, unit) in [
        (format!("{plain},{good}"), "Order size 1.5 BTC"),
        (format!("{small},{plain}"), "Order size 0.015 BTC"),
    ] {
        let Some(PlacementRefusal::Whole(reason)) = refused(&store, &rows) else {
            panic!("{rows}")
        };
        assert!(reason.starts_with(unit), "{reason}");
    }
    // A closing order is held to one step, not to the minimum.
    let close = row(
        "market",
        "sell",
        r#"{"unit":"base","value":0.015}"#,
        r#","reduceOnly":true"#,
    );
    assert_eq!(resolve(&store, &close).unwrap().0, [2.0]);
    assert_eq!(refused(&store, &close), None);
    assert!(matches!(
        refused(&store, &format!("{close},{small}")),
        Some(PlacementRefusal::Part { unsent, .. }) if unsent == [1]
    ));
}

/// Such a venue closes the whole position, whatever the size says.
#[test]
fn a_whole_position_stop_keeps_its_size_where_the_venue_ignores_it() {
    let store = store(market(Some(0.01), false, 1.0, 2.0));
    let stop = row(
        "stop_market",
        "sell",
        r#"{"unit":"base","value":0.004}"#,
        r#","close":true"#,
    );
    let Command::PlaceSizedOrders { orders, .. } = place(&stop) else {
        panic!("not sized")
    };
    let rules = Rules {
        minimum: &|market: &Market, _: OrderType| OrderMinimum::of_market(market),
        sizes: SizeRules {
            close_stops_ignore_size: true,
            ..SIZES
        },
        quantity_units: QuantityUnits::ContractCount as u32,
    };
    let (orders, told) = rules.resolve(&store, orders).unwrap();
    assert_eq!((orders[0].amount, told), (0.4, vec![]), "no size goes out");
}

/// A close or a stop cut short would leave part of the position open or unprotected.
#[test]
fn an_opening_order_rounds_down_and_a_closing_one_to_the_nearest_step() {
    let mut listed = market(Some(0.01), false, 1.0, 1.0);
    let perp = store(listed.clone());
    let sizes = |kind: &str, more: &str| {
        ["0.056", "0.054"].map(|value| {
            let size = format!(r#"{{"unit":"base","value":{value}}}"#);
            resolve(&perp, &row(kind, "sell", &size, more)).unwrap().0[0]
        })
    };
    assert_eq!(sizes("limit", ""), [5.0, 5.0]);
    assert_eq!(sizes("market", ""), [5.0, 5.0]);
    assert_eq!(sizes("market", r#","reduceOnly":true"#), [6.0, 5.0]);
    assert_eq!(sizes("market", r#","close":true"#), [6.0, 5.0]);
    for kind in ["stop_market", "take_profit_market", "trailing_stop_market"] {
        assert_eq!(sizes(kind, ""), [6.0, 5.0], "{kind}");
    }

    // An order the Store has not seen may be either, so only a size both rules agree on is taken.
    let rules = Rules {
        minimum: &|market: &Market, _: OrderType| OrderMinimum::of_market(market),
        sizes: SIZES,
        quantity_units: QuantityUnits::ContractCount as u32,
    };
    let unseen = |store: &Store, size| rules.resolve_amend(store, "1", "BTCUSDT", size);
    assert_eq!(unseen(&perp, OrderSize::Base(0.05)).unwrap().0, 5.0);
    assert_eq!(unseen(&perp, OrderSize::Base(0.054)).unwrap().0, 5.0);
    assert_eq!(
        unseen(&perp, OrderSize::Base(0.056)).unwrap_err().message,
        "This order isn't loaded yet, so its size can only change in steps of 0.01 BTC."
    );

    // Spot holds no position a close could leave open, so nothing there is larger than entered.
    listed.is_spot = Some(true);
    listed.limits.amount.min = 10.0;
    let spot = store(listed);
    assert_eq!(unseen(&spot, OrderSize::Base(0.156)).unwrap().0, 15.0);
    for kind in ["stop_market", "take_profit_market", "trailing_stop_market"] {
        let sell = |value| {
            let size = format!(r#"{{"unit":"base","value":{value}}}"#);
            row(kind, "sell", &size, "")
        };
        // A close is held to one step, never to the smallest opening order.
        let (amounts, told) = resolve(&spot, &sell("0.056")).unwrap();
        assert_eq!((amounts, told[0].sent), (vec![5.0], 0.05), "{kind}");
        for value in ["0.006", "0.0099"] {
            assert_eq!(
                reason(resolve(&spot, &sell(value))),
                format!("Order size {value} BTC is below OKX's smallest order step of 0.01 BTC.")
            );
        }
    }
}

/// A 0 that came from rounding would close the whole position as a stop.
#[test]
fn a_stop_too_small_to_send_never_becomes_the_whole_position() {
    let store = store(market(Some(0.01), false, 1.0, 1.0));
    for kind in ["stop_market", "take_profit_market", "trailing_stop_market"] {
        for value in ["0", "-1"] {
            let size = format!(r#"{{"unit":"base","value":{value}}}"#);
            reason(resolve(&store, &row(kind, "sell", &size, "")));
        }
        for value in ["0.004", "1e-300"] {
            let size = format!(r#"{{"unit":"base","value":{value}}}"#);
            let small = row(kind, "sell", &size, "");
            assert!(resolve(&store, &small).unwrap().0[0] > 0.0);
            assert!(matches!(
                refused(&store, &small),
                Some(PlacementRefusal::Whole(_))
            ));
        }
        let whole = row(kind, "sell", r#"{"unit":"position"}"#, "");
        assert_eq!(resolve(&store, &whole).unwrap(), (vec![0.0], vec![]));
    }
}

#[test]
fn the_whole_position_is_closed_by_its_exact_count() {
    let close = |side: &str| {
        row(
            "market",
            side,
            r#"{"unit":"position"}"#,
            r#","reduceOnly":true"#,
        )
    };
    let mut linear = store(market(Some(0.01), false, 1.0, 1.0));
    linear.set_positions(vec![
        position(PositionSide::Long, 0.29, 29.0),
        position(PositionSide::Short, 0.05, 5.0),
    ]);
    let (amounts, told) = resolve(&linear, &close("sell")).unwrap();
    assert_eq!(
        (amounts, told[0].sent, told[0].entered),
        (vec![29.0], 0.29, None)
    );
    assert_eq!(resolve(&linear, &close("buy")).unwrap().0, [5.0]);

    let mut inverse = store(market(Some(100.0), true, 1.0, 1.0));
    inverse.set_positions(vec![position(PositionSide::Long, 0.0071, 700.0)]);
    let units = QuantityUnits::InverseContractSized;
    let (amounts, told) = resolve_as(&inverse, units, &close("sell")).unwrap();
    assert_eq!((amounts, told[0].sent), (vec![7.0], 700.0));

    // No position on that side, two of them, and an order that could open one.
    reason(resolve_as(&inverse, units, &close("buy")));
    let mut two = store(market(None, false, 1.0, 1.0));
    let mut other = position(PositionSide::Long, 2.0, 2.0);
    other.id = "other".into();
    two.set_positions(vec![position(PositionSide::Long, 1.0, 1.0), other]);
    reason(resolve(&two, &close("sell")));
    reason(resolve(
        &linear,
        &row("market", "sell", r#"{"unit":"position"}"#, ""),
    ));
}

#[test]
fn a_batch_may_mix_sizes_and_amounts() {
    let store = store(market(Some(0.01), false, 1.0, 1.0));
    let plain = r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":3.5,"price":90}"#;
    let sized = limit(r#"{"unit":"base","value":0.07}"#);
    let (amounts, told) = resolve(&store, &format!("{plain},{sized}")).unwrap();
    assert_eq!(amounts, [3.5, 7.0], "an amount goes on as it came");
    assert_eq!((told.len(), told[0].index), (1, 1));
}

#[test]
fn an_unlisted_market_or_unknown_units_refuse() {
    let store = store(market(None, false, 1.0, 1.0));
    let size = limit(r#"{"unit":"base","value":1}"#);
    let refused = reason(resolve(&store, &size.replace("BTCUSDT", "NOPE")));
    assert_eq!(refused, "NOPE is not listed on OKX.");
}

/// Rounding to an unknown step leaves a size as it is, so 250 coins went out as 2.5 contracts.
#[test]
fn a_market_whose_step_is_not_known_takes_no_size() {
    for step in [0.0, -1.0] {
        let store = store(market(Some(100.0), false, step, 1.0));
        let size = limit(r#"{"unit":"base","value":250}"#);
        assert_eq!(
            reason(resolve(&store, &size)),
            "The order step of BTCUSDT is not known."
        );
    }
}

/// An older engine ignores a field it does not know, so a size may not ride on `amendOrder`.
#[test]
fn an_amend_with_a_size_is_a_command_of_its_own() {
    let amend = |json: &str| decode_command(json);
    let sized = r#"{"op":"amendOrderSize","command":3,"id":"1","symbol":"BTCUSDT","size":{"unit":"base","value":0.05},"price":91}"#;
    let Command::AmendOrderSize { size, price, .. } = amend(sized).unwrap() else {
        panic!("sized amend")
    };
    assert_eq!((size, price), (OrderSize::Base(0.05), Some(91.0)));
    let both = sized.replace(r#""price":91"#, r#""amount":5"#);
    assert!(amend(&both).is_err());
    assert!(amend(r#"{"op":"amendOrderSize","command":3,"id":"1","symbol":"BTCUSDT"}"#).is_err());
}
