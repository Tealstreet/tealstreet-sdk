use super::*;
use crate::model::*;

/// A position of 30 coins on a market whose contract is ten of them: 3 contracts.
pub(crate) fn store(contract_size: Option<f64>, held: &[(PositionSide, f64)]) -> Store {
    let mut store = Store::default();
    store.set_markets(vec![Market {
        id: "native".into(),
        symbol: "XRPUSDT".into(),
        pretty_symbol: None,
        base: "XRP".into(),
        quote: "USDT".into(),
        active: true,
        precision: Precision {
            amount: 1.,
            price: 0.0001,
        },
        limits: Limits {
            amount: MinMax { min: 1., max: 1e6 },
            leverage: MinMax { min: 1., max: 10. },
            price: None,
        },
        contract_size,
        is_expiring: None,
        is_inverse: None,
        is_spot: None,
        is_perpetual: Some(true),
        is_read_only: None,
        isolated_only: None,
        reduce_only_market: false,
        taker_fee: None,
        maker_fee: None,
    }]);
    store.set_positions(
        held.iter()
            .map(|(side, contracts)| Position {
                id: format!("{side:?}"),
                symbol: "XRPUSDT".into(),
                side: *side,
                entry_price: 1.,
                notional: *contracts,
                leverage: 5.,
                margin_type: None,
                position_mode: None,
                unrealized_pnl: 0.,
                realized_pnl: None,
                contracts: *contracts,
                liquidation_price: 0.,
                margin_size: None,
                last_update: None,
            })
            .collect(),
    );
    store
}

pub(crate) fn order(json: &str) -> PlaceOrderOpts {
    serde_json::from_str(json).unwrap()
}

pub(crate) fn stop(amount: f64) -> PlaceOrderOpts {
    order(&format!(
        r#"{{"symbol":"XRPUSDT","type":"stop_market","side":"sell","amount":{amount},"price":0.9,"reduceOnly":true}}"#
    ))
}

pub(crate) fn market(side: &str, amount: f64, reduce_only: bool) -> PlaceOrderOpts {
    order(&format!(
        r#"{{"symbol":"XRPUSDT","type":"market","side":"{side}","amount":{amount},"reduceOnly":{reduce_only}}}"#
    ))
}

fn never(_: &PlaceOrderOpts) -> bool {
    false
}

/// The size the last order of the command is sent with.
fn sent(store: &Store, mut orders: Vec<PlaceOrderOpts>) -> f64 {
    mark_whole(store, &mut orders, &never);
    orders.last().unwrap().amount
}

#[test]
fn a_stop_at_least_as_large_as_the_position_closes_all_of_it() {
    // (coins in a contract, coins held, size of the whole position in the order's unit)
    for (contract_size, held, whole) in [(Some(10.), 30., 3.), (None, 30., 30.)] {
        let store = store(contract_size, &[(PositionSide::Long, held)]);
        assert_eq!(sent(&store, vec![stop(whole)]), 0.);
        assert_eq!(sent(&store, vec![stop(whole * 2.)]), 0.);
        assert_eq!(sent(&store, vec![stop(whole - 1.)]), whole - 1.);
    }
}

#[test]
fn only_a_reduce_only_stop_that_may_grow_loses_its_size() {
    let store = store(Some(10.), &[(PositionSide::Long, 30.)]);
    let mut own = stop(3.);
    own.attached_stop_scope = Some(AttachedStopScope::Order);
    assert_eq!(sent(&store, vec![own]), 3.);
    let mut opening = stop(3.);
    opening.reduce_only = None;
    assert_eq!(sent(&store, vec![opening]), 3.);
    let mut wrong_side = stop(3.);
    wrong_side.side = OrderSide::Buy;
    assert_eq!(sent(&store, vec![wrong_side]), 3.);
    assert_eq!(sent(&store, vec![market("sell", 3., true)]), 3.);
}

#[test]
fn a_position_not_seen_counts_only_what_a_trusted_list_leaves_out() {
    let mut store = store(Some(10.), &[]);
    store.reconcile_positions(false);
    let with_entry = || vec![market("buy", 3., false), stop(3.)];
    assert_eq!(sent(&store, with_entry()), 3.);
    store.reconcile_positions(true);
    assert_eq!(sent(&store, with_entry()), 0.);
    assert_eq!(sent(&store, vec![stop(3.)]), 3.);
}

#[test]
fn the_market_orders_of_the_command_count_as_filled() {
    let store = store(Some(10.), &[(PositionSide::Long, 30.)]);
    assert_eq!(sent(&store, vec![market("buy", 2., false), stop(3.)]), 3.);
    assert_eq!(sent(&store, vec![market("buy", 2., false), stop(5.)]), 0.);
    assert_eq!(sent(&store, vec![market("sell", 1., true), stop(2.)]), 0.);
}

#[test]
fn in_hedge_mode_only_the_side_the_stop_closes_counts() {
    let mut store = store(
        Some(10.),
        &[(PositionSide::Long, 30.), (PositionSide::Short, 20.)],
    );
    store.set_hedged(true);
    assert_eq!(sent(&store, vec![stop(1.)]), 1.);
    assert_eq!(sent(&store, vec![stop(3.)]), 0.);
    // Opening or closing the short leaves the long as it is.
    for side in [market("sell", 1., false), market("buy", 1., true)] {
        assert_eq!(sent(&store, vec![side.clone(), stop(2.)]), 2.);
        assert_eq!(sent(&store, vec![side, stop(3.)]), 0.);
    }
}

#[test]
fn a_venue_can_name_stops_that_close_all_of_it_at_any_size() {
    let held = store(Some(10.), &[(PositionSide::Long, 30.)]);
    let mut orders = vec![stop(1.)];
    mark_whole(&held, &mut orders, &|_| true);
    assert_eq!(orders[0].amount, 0.);
    let mut own = stop(1.);
    own.attached_stop_scope = Some(AttachedStopScope::Order);
    let mut orders = vec![own];
    mark_whole(&held, &mut orders, &|_| true);
    assert_eq!(orders[0].amount, 1.);
}
