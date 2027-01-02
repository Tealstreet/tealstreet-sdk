//! The account-port adapter: one trade's policy [`Book`](crate::types::Book) inputs read from the
//! account's [`AlgoStore`] and the engine model it holds, as the TS hosts read them from an exchange
//! store (`cli-core`'s `buildCliEnforcedRiskBook`). Policy stays in the core; this only converts.

use std::rc::Rc;

use safe_cex_algos::AlgoStore;
use safe_cex_engine::model as engine;
use safe_cex_num::math_max;
pub use safe_cex_num::sizing::get_margin_currency;
use serde_json::Value;

use crate::currency::is_dollar_currency;
use crate::types::{
    Market, Order, OrderExtra, OrderHook, OrderSide, OrderStatus, OrderStopScope, OrderType,
    Position, PositionExtra, PositionMode, PositionSide, Precision,
};

/// safe-cex `DEFAULT_AMOUNT_PRECISION`: the lot step of a market that publishes none.
const DEFAULT_AMOUNT_PRECISION: f64 = 0.000_000_01;

/// What a book reads beside the [`AlgoStore`]'s own rows, given by the host (the TS frame store
/// carries all four). A native [`AlgoStore`] projects the currency balances and option symbols.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StoreExtras {
    /// `Store::currency_balances` (TS `balance.currencies`); `None` until a frame carries them.
    pub currency_balances: Option<Vec<engine::CurrencyBalance>>,
    /// `Store::balance_info_json`, parsed (TS `balance.info`).
    pub balance_info: Option<Value>,
    /// Native position sizes (`Store::position_output_extras(i)[0]`), aligned with `AlgoStore::positions`.
    pub contracts_native: Vec<Option<f64>>,
    /// Option markets (TS `market.option` set): the store holds them only under `product-semantics`.
    pub option_symbols: Vec<String>,
}

/// One trade as the store shows it: what every host's book is built from.
#[derive(Clone)]
pub struct TradeRead {
    pub market: Market,
    /// The smallest order the venue takes, in the units orders are sized in, or 0 (`Venue::order_minimum`).
    /// `market.limits.amount.min` alone is not that: OKX, BloFin and MEXC publish it in coins.
    pub minimum_amount: f64,
    /// `market.limits.amount.max`; 0 when unpublished.
    pub maximum_amount: f64,
    /// TS `reduceOnlyMarket(market)`.
    pub reduce_only_market: bool,
    pub balance_in_quote: bool,
    /// The margin-currency slice plus its unrealized PnL; NaN while no balance is
    /// loaded, or the margin coin has no row yet (`lacks_margin_row`).
    pub adjusted_balance: f64,
    pub positions: Vec<Position>,
    pub positions_loaded: bool,
    /// The list is known to hold every open position on this market (TS `listCovers`).
    pub positions_complete: bool,
    /// A stream gap may have outdated the list, which stays `positions_complete` (TS `loaded.positionsStale`).
    pub positions_stale: bool,
    /// The account reports hedge mode (TS `store.options.isHedged`), for a trade with no row to read it from.
    pub account_hedged: bool,
    /// The symbol's rows in store order, attached legs not folded.
    pub orders: Vec<Rc<Order>>,
    pub native_remaining: OrderHook<f64>,
    /// The ticker's positive last price.
    pub reference_price: Option<f64>,
    pub lot_step: Option<f64>,
    /// The ticker's raw bid and ask, `None` without a ticker.
    pub bid: Option<f64>,
    pub ask: Option<f64>,
    /// A quanto market's BTC price (TS `btcPriceOf`); the engine lists no quanto market.
    pub btc_price: Option<f64>,
}

fn positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

fn order_side(side: engine::OrderSide) -> OrderSide {
    match side {
        engine::OrderSide::Buy => OrderSide::Buy,
        engine::OrderSide::Sell => OrderSide::Sell,
    }
}

fn order_status(status: engine::OrderStatus) -> OrderStatus {
    match status {
        engine::OrderStatus::Open => OrderStatus::Open,
        engine::OrderStatus::Closed => OrderStatus::Closed,
        engine::OrderStatus::Canceled => OrderStatus::Canceled,
        engine::OrderStatus::Creating => OrderStatus::Creating,
        engine::OrderStatus::Updating => OrderStatus::Updating,
        engine::OrderStatus::Canceling => OrderStatus::Canceling,
    }
}

fn order_type(kind: engine::OrderType) -> OrderType {
    match kind {
        engine::OrderType::Market => OrderType::Market,
        engine::OrderType::Limit => OrderType::Limit,
        engine::OrderType::Conditional => OrderType::Conditional,
        engine::OrderType::StopLoss => OrderType::StopLoss,
        engine::OrderType::TakeProfit => OrderType::TakeProfit,
        engine::OrderType::TrailingStopLoss => OrderType::TrailingStopLoss,
    }
}

/// The safe-cex `Market` the TS store holds for an engine market. The engine models no quanto
/// market, so `info` is never set.
pub fn market_of(market: &engine::Market, option: bool) -> Market {
    Market {
        symbol: market.symbol.clone(),
        base: market.base.clone(),
        quote: market.quote.clone(),
        precision: Precision {
            amount: market.precision.amount,
            price: market.precision.price,
        },
        contract_size: market.contract_size,
        is_inverse: market.is_inverse,
        is_spot: market.is_spot,
        option: option.then(|| Value::Object(Default::default())),
        info: None,
        taker_fee: market.taker_fee,
    }
}

/// The safe-cex `Order` the TS store holds for an engine row (the fields the policy reads).
pub fn order_of(order: &engine::Order) -> Order {
    Order {
        id: order.id.clone(),
        parent_id: order.parent_id.clone(),
        status: order_status(order.status),
        symbol: order.symbol.clone(),
        order_type: order_type(order.kind),
        side: order_side(order.side),
        price: order.price,
        amount: order.amount,
        filled: order.filled,
        remaining: order.remaining,
        reduce_only: order.reduce_only,
        close: order.close,
        client_order_id: order.client_order_id.clone(),
        last_update: order.last_update,
        take_profit: order.take_profit,
        stop_loss: order.stop_loss,
        extra: order.extra.as_ref().map(|extra| OrderExtra {
            stop_scope: extra.stop_scope.map(|scope| match scope {
                engine::StopScope::Position => OrderStopScope::Position,
                engine::StopScope::Standalone => OrderStopScope::Standalone,
            }),
            conditional_order_price: extra.conditional_order_price,
            filled_in_placement_units: extra.filled_in_placement_units,
        }),
    }
}

/// The safe-cex `Position` the TS store holds: a NaN notional is `null`, and the native size, when
/// the engine has one, rides in `extra.contractsNative`.
pub fn position_of(position: &engine::Position, contracts_native: Option<f64>) -> Position {
    Position {
        symbol: position.symbol.clone(),
        side: match position.side {
            engine::PositionSide::Long => PositionSide::Long,
            engine::PositionSide::Short => PositionSide::Short,
        },
        entry_price: position.entry_price,
        notional: (!position.notional.is_nan()).then_some(position.notional),
        contracts: position.contracts,
        position_mode: position.position_mode.map(|mode| match mode {
            engine::PositionMode::Hedged => PositionMode::Hedged,
            engine::PositionMode::Oneway => PositionMode::OneWay,
        }),
        extra: contracts_native.map(|native| PositionExtra {
            contracts_native: Some(native),
        }),
    }
}

/// `balance.currencies?.[currency]`: an object keyed by currency, so a repeated one is the last.
fn currency_balance<'a>(extras: &'a StoreExtras, currency: &str) -> Option<&'a engine::Balance> {
    extras
        .currency_balances
        .as_ref()?
        .iter()
        .rev()
        .find(|row| row.currency == currency)
        .map(|row| &row.balance)
}

fn info_field<'a>(extras: &'a StoreExtras, key: &str) -> Option<&'a Value> {
    extras.balance_info.as_ref()?.as_object()?.get(key)
}

/// JS truthiness of a JSON value.
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    }
}

/// TS: getBalanceSlice. The margin currency's own balance where the venue reports one.
pub fn balance_slice(
    balance: Option<&engine::Balance>,
    extras: &StoreExtras,
    market: &Market,
) -> Option<engine::Balance> {
    let balance = balance?;
    let margin_currency = get_margin_currency(Some(market), "");
    if margin_currency.is_empty() {
        return Some(balance.clone());
    }
    if let Some(slice) = currency_balance(extras, margin_currency) {
        return Some(slice.clone());
    }
    if market.is_inverse == Some(true) && truthy(info_field(extras, "coinMargined")) {
        return Some(engine::Balance::default());
    }
    Some(balance.clone())
}

/// TS: lacksMarginRow. Currencies are listed, but not the coin `market` is margined in: its balance
/// is not read yet, and the account's total is other money. A missing dollar currency still reads
/// the total, and Binance COIN-M's missing coin is a real 0.
pub fn lacks_margin_row(extras: &StoreExtras, market: &Market) -> bool {
    let currency = get_margin_currency(Some(market), "");
    !currency.is_empty()
        && !is_dollar_currency(currency)
        && extras
            .currency_balances
            .as_ref()
            .is_some_and(|rows| !rows.is_empty())
        && currency_balance(extras, currency).is_none()
        && !(market.is_inverse == Some(true) && truthy(info_field(extras, "coinMargined")))
}

/// TS: cliBalanceInQuote. Bybit inverse on a unified account, and venues that report only a USD
/// aggregate where the margin coin should be. An unloaded balance proves nothing.
pub fn balance_in_quote(
    venue: &str,
    market: &Market,
    balance: Option<&engine::Balance>,
    extras: &StoreExtras,
) -> bool {
    if market.is_inverse == Some(true)
        && venue == "bybitinverse"
        && let Some(Value::String(account_type)) = info_field(extras, "accountType")
        && account_type.to_uppercase() == "UNIFIED"
    {
        return true;
    }
    if balance.is_none() {
        return false;
    }
    let margin_currency = get_margin_currency(Some(market), &market.quote);
    margin_currency != market.quote && currency_balance(extras, margin_currency).is_none()
}

/// TS: cliNativeLotStep (`nativeAmountRules`' step). Undefined where the venue's units are unknown
/// (MEXC without a contract size).
pub fn native_lot_step(market: &Market, venue: &str) -> Option<f64> {
    let step = if venue != "mexc" {
        let amount = market.precision.amount;
        if amount == 0.0 || amount.is_nan() {
            DEFAULT_AMOUNT_PRECISION
        } else {
            amount
        }
    } else {
        let size = market.contract_size?;
        if !size.is_finite() || size <= 0.0 || market.is_inverse == Some(true) {
            return None;
        }
        let step = market.precision.amount / size;
        if !step.is_finite() || step <= 0.0 {
            return None;
        }
        step
    };
    positive(step).then_some(step)
}

/// TS: cliNativeRemaining. Exact venue leaves when the adapter supplies them, zero included. Keyed
/// by order id, since a folded entry is a copy of its row; the store holds one row per id.
pub fn native_remaining_of(rows: &[&engine::Order]) -> OrderHook<f64> {
    let native: Vec<(String, f64)> = rows
        .iter()
        .filter_map(|row| {
            let remaining = row.extra.as_ref()?.remaining_native?;
            Some((row.id.clone(), remaining))
        })
        .collect();
    Rc::new(move |order: &Rc<Order>| {
        native
            .iter()
            .find(|(id, _)| *id == order.id)
            .map_or(order.remaining, |(_, remaining)| *remaining)
    })
}

/// TS: sameNativeAmount.
pub(crate) fn same_native_amount(a: f64, b: f64) -> bool {
    a.is_finite()
        && b.is_finite()
        && (a - b).abs() <= f64::EPSILON * math_max(1.0, math_max(a.abs(), b.abs())) * 8.0
}

/// TS: orderNativeFilled. An order's fills in the unit an amend's amount is in: the exchange's own
/// count, else `filled` where no native leaves say otherwise. Beside native leaves `filled` is native
/// only where the two add up to `amount`; else it is coins, and unknown (TEAL-1161).
pub(crate) fn known_native_filled(order: &Order, remaining_native: Option<f64>) -> Option<f64> {
    let known = order
        .extra
        .as_ref()
        .and_then(|extra| extra.filled_in_placement_units);
    let filled = known.unwrap_or(order.filled);
    if !filled.is_finite() || filled < 0.0 {
        return None;
    }
    match remaining_native {
        Some(remaining) if known.is_none() && filled != 0.0 => {
            same_native_amount(filled + remaining, order.amount).then_some(filled)
        }
        _ => Some(filled),
    }
}

/// TS: nativeFilledOf. What a resting order has filled, in the unit orders are placed in, given its
/// exact `remaining` in that unit; `None` when it has filled nothing. For the risk count, which must not
/// read an unknown fill as none: it takes the ratio of `filled` and `remaining` there. That is exact
/// where the two share a unit, and too large on an inverse row that does not add up (TEAL-1641).
pub(crate) fn native_filled_of(order: &Order, remaining: f64) -> Option<f64> {
    if !(order.remaining > 0.0 && order.filled.is_finite() && order.filled > 0.0) {
        return None;
    }
    known_native_filled(order, Some(remaining))
        .filter(|filled| *filled > 0.0)
        .or(Some(remaining * order.filled / order.remaining))
}

/// TS: tickerLast. The ticker's last price when positive.
pub fn ticker_last(store: &AlgoStore, symbol: &str) -> Option<f64> {
    let last = store.tickers.get(symbol)?.last;
    positive(last).then_some(last)
}

/// The venue's smallest order of either kind: the engine still holds each order to its own kind's.
fn smallest_order(store: &AlgoStore, listed: &engine::Market) -> f64 {
    store
        .order_minimums
        .get(&listed.symbol)
        .map_or(listed.limits.amount.min, |minimums| {
            minimums.limit.amount.min(minimums.market.amount)
        })
}

/// One trade read from the store, or `None` while its market is not listed.
pub fn read_trade(store: &AlgoStore, extras: &StoreExtras, symbol: &str) -> Option<TradeRead> {
    let listed = store.markets.get(symbol)?;
    let option = extras.option_symbols.iter().any(|s| s == symbol);
    let market = market_of(listed, option);
    let balance = store.balance.as_ref();
    let adjusted_balance = if lacks_margin_row(extras, &market) {
        f64::NAN // no reading, so what is priced from it waits
    } else {
        balance_slice(balance, extras, &market).map_or(f64::NAN, |slice| slice.total + slice.upnl)
    };
    let positions = store
        .positions
        .iter()
        .enumerate()
        .filter(|(_, position)| position.symbol == symbol)
        .map(|(i, position)| {
            position_of(position, extras.contracts_native.get(i).copied().flatten())
        })
        .collect();
    let rows: Vec<&engine::Order> = store
        .orders
        .iter()
        .filter(|order| order.symbol == symbol)
        .collect();
    let ticker = store.tickers.get(symbol);
    Some(TradeRead {
        minimum_amount: smallest_order(store, listed),
        maximum_amount: listed.limits.amount.max,
        reduce_only_market: listed.reduce_only_market,
        balance_in_quote: balance_in_quote(&store.venue, &market, balance, extras),
        adjusted_balance,
        positions,
        positions_loaded: store.loaded.is_some_and(|loaded| loaded.positions),
        positions_complete: store.positions_complete_for(symbol),
        positions_stale: store.loaded.is_some_and(|loaded| loaded.positions_stale),
        // the algo store holds no account mode; a host that knows it sets it
        account_hedged: false,
        orders: rows.iter().map(|row| Rc::new(order_of(row))).collect(),
        native_remaining: native_remaining_of(&rows),
        reference_price: ticker_last(store, symbol),
        lot_step: native_lot_step(&market, &store.venue),
        bid: ticker.map(|t| t.bid),
        ask: ticker.map(|t| t.ask),
        btc_price: None,
        market,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use safe_cex_engine::order_minimum::{OrderMinimum, OrderMinimums};

    pub(crate) fn engine_market(symbol: &str) -> engine::Market {
        engine::Market {
            id: symbol.into(),
            symbol: symbol.into(),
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
                    min: 0.002,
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
            reduce_only_market: true,
            taker_fee: Some(0.0005),
            maker_fee: None,
        }
    }

    pub(crate) fn engine_order(id: &str, symbol: &str) -> engine::Order {
        let mut order = engine::CancelOrderRef {
            id: id.into(),
            symbol: symbol.into(),
        }
        .limit_stand_in();
        order.price = 60_000.0;
        order.amount = 0.5;
        order.remaining = 0.5;
        order
    }

    pub(crate) fn engine_position(symbol: &str, notional: f64) -> engine::Position {
        engine::Position {
            id: format!("{symbol}:long"),
            symbol: symbol.into(),
            side: engine::PositionSide::Long,
            entry_price: 60_000.0,
            notional,
            leverage: 10.0,
            margin_type: None,
            position_mode: Some(engine::PositionMode::Oneway),
            unrealized_pnl: 0.0,
            realized_pnl: None,
            contracts: 0.1,
            liquidation_price: f64::NAN,
            margin_size: None,
            last_update: None,
        }
    }

    fn balance(total: f64, upnl: f64) -> engine::Balance {
        engine::Balance {
            used: 0.0,
            free: total,
            total,
            upnl,
        }
    }

    fn inverse() -> Market {
        let mut market = market_of(&engine_market("BTCUSD"), false);
        market.is_inverse = Some(true);
        market.quote = "USD".into();
        market
    }

    #[test]
    fn a_market_converts_field_for_field_and_carries_its_option_flag() {
        let market = market_of(&engine_market("BTCUSDT"), false);
        assert_eq!(market.symbol, "BTCUSDT");
        assert_eq!(
            market.precision,
            Precision {
                amount: 0.001,
                price: 0.1
            }
        );
        assert_eq!(market.taker_fee, Some(0.0005));
        assert_eq!(market.is_inverse, Some(false));
        assert!(market.option.is_none() && market.info.is_none());
        assert!(market_of(&engine_market("X"), true).option.is_some());
    }

    #[test]
    fn an_order_keeps_its_terms_and_its_stop_scope() {
        let mut row = engine_order("o1", "BTCUSDT");
        row.kind = engine::OrderType::StopLoss;
        row.side = engine::OrderSide::Sell;
        row.status = engine::OrderStatus::Canceling;
        row.stop_loss = Some(59_000.0);
        row.extra = Some(engine::OrderExtra {
            stop_scope: Some(engine::StopScope::Position),
            conditional_order_price: Some(58_900.0),
            remaining_native: Some(0.25),
            filled_in_placement_units: Some(0.75),
            ..Default::default()
        });
        let order = order_of(&row);
        assert_eq!(order.order_type, OrderType::StopLoss);
        assert_eq!(order.side, OrderSide::Sell);
        assert_eq!(order.status, OrderStatus::Canceling);
        assert_eq!(order.stop_loss, Some(59_000.0));
        assert_eq!(
            order.extra,
            Some(OrderExtra {
                stop_scope: Some(OrderStopScope::Position),
                conditional_order_price: Some(58_900.0),
                filled_in_placement_units: Some(0.75),
            })
        );
        assert!(order_of(&engine_order("o2", "BTCUSDT")).extra.is_none());
    }

    #[test]
    fn a_position_reads_a_nan_notional_as_null_and_carries_its_native_size() {
        let position = position_of(&engine_position("BTCUSDT", f64::NAN), Some(0.1));
        assert_eq!(position.notional, None);
        assert_eq!(position.position_mode, Some(PositionMode::OneWay));
        assert_eq!(
            position.extra,
            Some(PositionExtra {
                contracts_native: Some(0.1)
            })
        );
        let plain = position_of(&engine_position("BTCUSDT", 6_000.0), None);
        assert_eq!(plain.notional, Some(6_000.0));
        assert!(plain.extra.is_none());
    }

    #[test]
    fn native_remaining_prefers_the_venue_leaves_zero_included() {
        let mut exact = engine_order("o1", "S");
        exact.extra = Some(engine::OrderExtra {
            remaining_native: Some(0.0),
            ..Default::default()
        });
        let plain = engine_order("o2", "S");
        let hook = native_remaining_of(&[&exact, &plain]);
        assert_eq!(hook(&Rc::new(order_of(&exact))), 0.0);
        assert_eq!(hook(&Rc::new(order_of(&plain))), 0.5);
    }

    /// TEAL-1641: an inverse row can have its remaining size in coins and its filled size in contracts.
    #[test]
    fn the_filled_part_is_read_in_the_unit_it_is_in() {
        let filled = |amount: f64, filled: f64, remaining: f64, left: f64| {
            let mut row = engine_order("o1", "S");
            (row.amount, row.filled, row.remaining) = (amount, filled, remaining);
            native_filled_of(&order_of(&row), left)
        };
        assert_eq!(filled(1_000.0, 100.0, 0.3, 900.0), Some(100.0));
        // it does not add up: counted too large, never as nothing
        assert_eq!(
            filled(1_001.0, 100.0, 0.3, 900.0),
            Some(900.0 * 100.0 / 0.3)
        );
        // 100 coins a contract: 2 filled, 3 left
        assert_eq!(filled(500.0, 200.0, 300.0, 3.0), Some(2.0));
        assert_eq!(filled(0.5, 0.2, 0.3, 0.3), Some(0.2));
        assert_eq!(filled(1_000.0, 0.0, 0.3, 1_000.0), None);
        assert_eq!(filled(1_000.0, 1_000.0, 0.0, 0.0), None);

        // the exchange's own count comes first
        let mut row = engine_order("o1", "S");
        (row.amount, row.filled, row.remaining) = (10.0, 0.1, 0.2);
        row.extra = Some(engine::OrderExtra {
            filled_in_placement_units: Some(3.0),
            ..Default::default()
        });
        assert_eq!(native_filled_of(&order_of(&row), 7.0), Some(3.0));
    }

    #[test]
    fn the_balance_slice_is_the_margin_currency_where_the_venue_reports_one() {
        let aggregate = balance(1_000.0, -10.0);
        let linear = market_of(&engine_market("BTCUSDT"), false);
        let none = StoreExtras::default();
        assert_eq!(balance_slice(None, &none, &linear), None);
        assert_eq!(
            balance_slice(Some(&aggregate), &none, &linear),
            Some(aggregate.clone())
        );
        let btc = StoreExtras {
            currency_balances: Some(vec![
                engine::CurrencyBalance {
                    currency: "BTC".into(),
                    balance: balance(1.0, 0.0),
                },
                engine::CurrencyBalance {
                    currency: "BTC".into(),
                    balance: balance(2.0, 0.5),
                },
            ]),
            ..Default::default()
        };
        assert_eq!(
            balance_slice(Some(&aggregate), &btc, &inverse()),
            Some(balance(2.0, 0.5))
        );
        let coin_margined = StoreExtras {
            balance_info: Some(serde_json::json!({ "coinMargined": true })),
            ..Default::default()
        };
        assert_eq!(
            balance_slice(Some(&aggregate), &coin_margined, &inverse()),
            Some(engine::Balance::default())
        );
    }

    #[test]
    fn an_inverse_balance_is_in_quote_on_a_unified_bybit_account_or_without_its_coin() {
        let aggregate = balance(1_000.0, 0.0);
        let unified = StoreExtras {
            balance_info: Some(serde_json::json!({ "accountType": "unified" })),
            ..Default::default()
        };
        assert!(balance_in_quote("bybitinverse", &inverse(), None, &unified));
        assert!(!balance_in_quote("bybit", &inverse(), None, &unified));
        assert!(balance_in_quote(
            "bitmex",
            &inverse(),
            Some(&aggregate),
            &StoreExtras::default()
        ));
        let held = StoreExtras {
            currency_balances: Some(vec![engine::CurrencyBalance {
                currency: "BTC".into(),
                balance: balance(1.0, 0.0),
            }]),
            ..Default::default()
        };
        assert!(!balance_in_quote(
            "bitmex",
            &inverse(),
            Some(&aggregate),
            &held
        ));
        let linear = market_of(&engine_market("BTCUSDT"), false);
        assert!(!balance_in_quote(
            "binance",
            &linear,
            Some(&aggregate),
            &StoreExtras::default()
        ));
    }

    #[test]
    fn the_lot_step_is_native_and_unknown_on_mexc_without_a_contract_size() {
        let mut market = market_of(&engine_market("BTCUSDT"), false);
        assert_eq!(native_lot_step(&market, "binance"), Some(0.001));
        market.contract_size = Some(0.0001);
        assert_eq!(native_lot_step(&market, "mexc"), Some(0.001 / 0.0001));
        market.contract_size = None;
        assert_eq!(native_lot_step(&market, "mexc"), None);
        market.precision.amount = 0.0;
        assert_eq!(
            native_lot_step(&market, "binance"),
            Some(DEFAULT_AMOUNT_PRECISION)
        );
        market.precision.amount = -1.0;
        assert_eq!(native_lot_step(&market, "binance"), None);
    }

    /// Each venue publishes its minimum in its own unit; an order is held to it in the unit it is sized in.
    #[test]
    fn the_smallest_order_is_in_each_venues_order_units() {
        type Of = fn(&engine::Market) -> OrderMinimum;
        let cases: [(&str, f64, f64, Of, f64); 6] = [
            // 10 DOGE published, 1000 DOGE a contract: 0.01 contract
            ("okx", 1_000.0, 10.0, OrderMinimum::in_contracts, 0.01),
            ("blofin", 1_000.0, 100.0, OrderMinimum::in_contracts, 0.1),
            ("mexc", 100.0, 100.0, OrderMinimum::scaled_to_contracts, 1.0),
            // published in contracts already
            ("kucoin", 100.0, 1.0, OrderMinimum::of_contract_market, 1.0),
            // orders are sized in coins, whatever a contract holds
            ("bitrue", 10.0, 10.0, OrderMinimum::of_market, 10.0),
            ("binance", 1.0, 5.0, OrderMinimum::of_market, 5.0),
        ];
        for (venue, contract_size, published, of, expected) in cases {
            let mut listed = engine_market("DOGEUSDT");
            listed.contract_size = Some(contract_size);
            listed.limits.amount.min = published;
            let minimum = of(&listed);
            let mut store = AlgoStore {
                venue: venue.into(),
                ..Default::default()
            };
            store.order_minimums.insert(
                "DOGEUSDT".into(),
                OrderMinimums {
                    symbol: "DOGEUSDT".into(),
                    limit: minimum,
                    // a venue may hold market orders to more: the engine checks that itself
                    market: OrderMinimum {
                        amount: minimum.amount * 2.0,
                        ..minimum
                    },
                },
            );
            store.markets.insert("DOGEUSDT".into(), listed);
            let trade = read_trade(&store, &StoreExtras::default(), "DOGEUSDT").expect("listed");
            assert!(
                (trade.minimum_amount - expected).abs() < 1e-12,
                "{venue}: {}",
                trade.minimum_amount
            );
        }
    }

    #[test]
    fn a_trade_reads_only_its_own_symbol() {
        let mut store = AlgoStore {
            venue: "binance".into(),
            ..Default::default()
        };
        store
            .markets
            .insert("BTCUSDT".into(), engine_market("BTCUSDT"));
        store.orders = vec![engine_order("a", "BTCUSDT"), engine_order("b", "ETHUSDT")];
        store.positions = vec![
            engine_position("ETHUSDT", 1.0),
            engine_position("BTCUSDT", 6_000.0),
        ];
        store.tickers.insert(
            "BTCUSDT".into(),
            engine::Ticker {
                symbol: "BTCUSDT".into(),
                last: 60_000.0,
                bid: 59_990.0,
                ask: 60_010.0,
                ..Default::default()
            },
        );
        store.balance = Some(balance(10_000.0, 25.0));
        store.loaded = Some(engine::Loaded {
            positions: true,
            ..Default::default()
        });
        let extras = StoreExtras {
            contracts_native: vec![None, Some(0.1)],
            ..Default::default()
        };
        assert!(read_trade(&store, &extras, "ETHUSDT").is_none());
        let trade = read_trade(&store, &extras, "BTCUSDT").expect("listed");
        assert_eq!(trade.orders.len(), 1);
        assert_eq!(trade.orders[0].id, "a");
        assert_eq!(trade.positions.len(), 1);
        assert_eq!(
            trade.positions[0].extra,
            Some(PositionExtra {
                contracts_native: Some(0.1)
            })
        );
        assert_eq!(trade.adjusted_balance, 10_025.0);
        assert_eq!(trade.reference_price, Some(60_000.0));
        assert_eq!((trade.bid, trade.ask), (Some(59_990.0), Some(60_010.0)));
        assert_eq!(trade.lot_step, Some(0.001));
        assert_eq!(trade.minimum_amount, 0.002);
        assert!(trade.positions_loaded && trade.reduce_only_market && !trade.balance_in_quote);
        // currencies listed, but not the coin an inverse market is margined in: no reading
        let mut inverse = engine_market("BTCUSD");
        inverse.is_inverse = Some(true);
        store.markets.insert("BTCUSD".into(), inverse);
        let listed = |currency: &str| StoreExtras {
            currency_balances: Some(vec![engine::CurrencyBalance {
                currency: currency.into(),
                balance: balance(0.5, 0.0),
            }]),
            ..Default::default()
        };
        let adjusted = |extras: &StoreExtras, symbol: &str| {
            read_trade(&store, extras, symbol).unwrap().adjusted_balance
        };
        assert!(adjusted(&listed("USDT"), "BTCUSD").is_nan());
        assert_eq!(adjusted(&listed("BTC"), "BTCUSD"), 0.5);
        assert_eq!(adjusted(&StoreExtras::default(), "BTCUSD"), 10_025.0);
        assert_eq!(adjusted(&listed("USDC"), "BTCUSDT"), 10_025.0);
        store.balance = None;
        assert!(
            read_trade(&store, &extras, "BTCUSDT")
                .unwrap()
                .adjusted_balance
                .is_nan()
        );
    }
}
