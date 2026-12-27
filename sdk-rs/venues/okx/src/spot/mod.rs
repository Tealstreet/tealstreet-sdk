//! OKX Global cash spot product rules shared by live and demo.
use crate::{InstrumentType, Okx, Options, Product, wire};
use safe_cex_engine::model::{
    Balance, CurrencyBalance, Limits, Market, MinMax, OrderSide, OrderType, PlaceOrderOpts,
    Precision, StopTriggerType, TimeInForce,
};
use serde::Deserialize;
use std::collections::HashSet;

impl Okx {
    pub fn new_spot(mut options: Options) -> Self {
        options.eea = false;
        let mut venue = Self::new(options);
        venue.spot = Some(SpotBalances::default());
        venue
    }

    pub(crate) fn is_spot(&self) -> bool {
        self.spot.is_some()
    }

    pub(crate) fn cash_order(&self, mode: &str) -> bool {
        !self.is_spot() || cash_mode(mode)
    }
}

pub(crate) fn cash_mode(mode: &str) -> bool {
    matches!(mode, "" | "cash")
}

pub(super) fn symbol(inst_id: &str) -> String {
    inst_id.replace('-', "")
}

pub(super) fn market(row: &wire::Instrument<'_>) -> Option<(Market, Product)> {
    let positive = |text: &str| {
        text.parse::<f64>()
            .ok()
            .filter(|n| n.is_finite() && *n > 0.0)
    };
    let min = positive(row.min_sz)?;
    let max = positive(row.max_lmt_sz)?;
    if row.base_ccy.is_empty() || row.quote_ccy.is_empty() || max < min {
        return None;
    }
    Some((
        Market {
            id: row.inst_id.into(),
            symbol: symbol(row.inst_id),
            base: row.base_ccy.to_uppercase(),
            quote: row.quote_ccy.to_uppercase(),
            active: row.state == "live",
            precision: Precision {
                amount: positive(row.lot_sz)?,
                price: positive(row.tick_sz)?,
            },
            limits: Limits {
                amount: MinMax { min, max },
                leverage: MinMax { min: 1.0, max: 1.0 },
                price: None,
            },
            is_spot: Some(true),
            pretty_symbol: Some(format!("{}/{}", row.base_ccy, row.quote_ccy)),
            contract_size: None,
            is_expiring: None,
            is_inverse: None,
            is_perpetual: Some(false),
            is_read_only: None,
            isolated_only: None,
            reduce_only_market: false,
            taker_fee: None,
            maker_fee: None,
        },
        Product {
            kind: InstrumentType::Spot,
            underlying: row.inst_id.into(),
            settle_ccy: row.quote_ccy.into(),
        },
    ))
}

#[derive(Default)]
pub(super) struct SpotBalances {
    pub in_flight: bool,
    /// A refresh asked for while a read was out, which may predate its cause: read again after it.
    pub reread: bool,
    /// Some nonzero currency still waits for a public price, which must revalue the total.
    pub unvalued: bool,
    /// A full balance read has landed. Pushes before it may name only some currencies.
    pub seeded: bool,
    rows: BalanceRows,
    updated: HashSet<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Account<'a> {
    #[serde(borrow)]
    details: Vec<Currency<'a>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Currency<'a> {
    ccy: &'a str,
    cash_bal: &'a str,
    #[serde(default)]
    avail_bal: &'a str,
    #[serde(default)]
    frozen_bal: &'a str,
    #[serde(default)]
    eq: &'a str,
    #[serde(default)]
    eq_usd: &'a str,
}

pub(crate) type BalanceRows = Vec<(CurrencyBalance, Option<f64>)>;

pub(super) fn balance_rows(item: &str) -> Option<BalanceRows> {
    let account: Account<'_> = serde_json::from_str(item).ok()?;
    let mut rows: BalanceRows = Vec::with_capacity(account.details.len());
    let finite = |value: &str| value.parse::<f64>().ok().filter(|n| n.is_finite());
    for currency in account.details {
        if currency.ccy.is_empty() || rows.iter().any(|(row, _)| row.currency == currency.ccy) {
            return None;
        }
        let total = finite(currency.cash_bal)?;
        let free = if !currency.avail_bal.is_empty() {
            finite(currency.avail_bal)?
        } else if !currency.frozen_bal.is_empty() {
            total - finite(currency.frozen_bal)?
        } else if total == 0.0 {
            0.0
        } else {
            return None;
        };
        let balance = Balance {
            free,
            used: total - free,
            total,
            upnl: 0.0,
        };
        if !free.is_finite() || !balance.used.is_finite() {
            return None;
        }
        let rate = finite(currency.eq_usd)
            .zip(finite(currency.eq))
            .map(|(usd, eq)| usd / eq)
            .filter(|rate| rate.is_finite() && *rate >= 0.0);
        rows.push((
            CurrencyBalance {
                currency: currency.ccy.into(),
                balance,
            },
            rate,
        ));
    }
    Some(rows)
}

impl SpotBalances {
    pub(super) fn begin_read(&mut self) {
        self.updated.clear();
        self.in_flight = true;
    }

    pub(super) fn replace(&mut self, mut rows: BalanceRows) {
        // A partial account push received during the read wins for its currencies.
        rows.retain(|(row, _)| !self.updated.contains(&row.currency));
        rows.extend(
            self.rows
                .drain(..)
                .filter(|(row, _)| self.updated.contains(&row.currency)),
        );
        self.updated.clear();
        self.rows = rows;
        self.seeded = true;
    }

    pub(super) fn update(&mut self, rows: BalanceRows) {
        for row in rows {
            if self.in_flight {
                self.updated.insert(row.0.currency.clone());
            }
            if let Some(current) = self
                .rows
                .iter_mut()
                .find(|(current, _)| current.currency == row.0.currency)
            {
                *current = row;
            } else {
                self.rows.push(row);
            }
        }
    }

    pub(super) fn publish(&mut self, store: &mut safe_cex_engine::Store) {
        store.set_currency_balances(self.rows.iter().map(|(row, _)| row.clone()).collect());
        self.publish_aggregate(store);
    }

    pub(super) fn publish_aggregate(&mut self, store: &mut safe_cex_engine::Store) {
        self.unvalued = true;
        let mut aggregate = Balance::default();
        let mut awaiting_price = false;
        for (row, rate) in &self.rows {
            let balance = &row.balance;
            if balance.total == 0.0 && balance.free == 0.0 {
                continue;
            }
            let priced = rate
                .filter(|rate| *rate > 0.0)
                .or_else(|| Okx::public_currency_rate(store, &row.currency));
            // OKX values a coin with no market at zero; that answer stands only without a public price.
            let Some(rate) = priced.or(*rate) else { return };
            awaiting_price |= priced.is_none() && Okx::has_usd_market(store, &row.currency);
            aggregate.total += balance.total * rate;
            aggregate.free += balance.free * rate;
            aggregate.used += balance.used * rate;
        }
        if [aggregate.total, aggregate.free, aggregate.used]
            .iter()
            .all(|n| n.is_finite())
        {
            store.set_balance(aggregate);
            self.unvalued = awaiting_price;
        }
    }
}

/// Both triggers on a conditional with no separate entry denote one native OCO.
pub(super) fn is_oco(order: &PlaceOrderOpts) -> bool {
    order.kind == OrderType::Conditional
        && order.price.is_none()
        && order.trigger_price.is_none()
        && order.stop_loss.is_some_and(|px| px != 0.0)
        && order.take_profit.is_some_and(|px| px != 0.0)
}

pub(super) fn price(value: f64, market: &Market) -> Result<String, String> {
    if !value.is_finite() {
        return Err("OKX Spot price must be finite".into());
    }
    let price = safe_cex_engine::num::adjust(value, market.precision.price);
    if price.is_finite() && price > 0.0 {
        Ok(safe_cex_engine::num::format(price))
    } else {
        Err("OKX Spot price must be positive after tick adjustment".into())
    }
}

/// Why a buy marked to only reduce or close a position is refused: Spot holds no short,
/// so it would spend cash under a label that promises it can't.
pub(super) fn position_only_buy(order: &PlaceOrderOpts) -> Option<&'static str> {
    if order.side != OrderSide::Buy {
        None
    } else if order.reduce_only == Some(true) {
        Some("Reduce only can't be used on a Spot buy: there is no position to reduce.")
    } else if order.close == Some(true) {
        Some("Close can't be used on a Spot buy: there is no position to close.")
    } else {
        None
    }
}

pub(super) fn validate_order(order: &PlaceOrderOpts, market: &Market) -> Result<(), String> {
    if market.is_spot != Some(true) || !market.active {
        return Err("OKX Spot requires a live spot market".into());
    }
    if !order.amount.is_finite() {
        return Err("OKX Spot order amount must be finite".into());
    }
    let size = safe_cex_engine::num::adjust(order.amount, market.precision.amount);
    if !size.is_finite() || size < market.limits.amount.min || size > market.limits.amount.max {
        return Err("OKX Spot order amount is outside the market limits".into());
    }
    if [
        order.trigger_type,
        order.sl_trigger_type,
        order.tp_trigger_type,
    ]
    .into_iter()
    .flatten()
    .any(|source| source != StopTriggerType::LastPrice)
    {
        return Err("OKX Spot trigger orders use Last price".into());
    }
    if order.time_in_force.is_some_and(|tif| {
        tif != TimeInForce::GoodTillCancel
            && !(tif == TimeInForce::PostOnly && order.kind == OrderType::Limit)
    }) {
        return Err("OKX Spot supports GTC and post-only limit orders".into());
    }
    if is_oco(order) {
        if order.side == OrderSide::Buy {
            return Err("OKX Spot OCO market legs require a sell size in base currency".into());
        }
        return Ok(());
    }
    if order.has_attached_legs() {
        return Err("OKX Spot accepts SL and TP together as a standalone OCO".into());
    }
    match order.kind {
        OrderType::Limit | OrderType::StopLoss | OrderType::TakeProfit => {
            price(order.price.unwrap_or_default(), market)?;
        }
        OrderType::Conditional => {
            price(order.trigger_price.unwrap_or_default(), market)?;
            if let Some(limit) = order.price.filter(|px| *px != 0.0) {
                price(limit, market)?;
            } else if order.side == OrderSide::Buy {
                return Err("OKX Spot buy triggers require a limit price".into());
            }
        }
        OrderType::Market => (),
        _ => return Err("Unsupported OKX Spot order type".into()),
    }
    if order.trigger_price.is_some()
        && order.kind != OrderType::Conditional
        && !order.redundant_protective_trigger()
    {
        return Err("Select a conditional order for a separate trigger price".into());
    }
    Ok(())
}

/// Market orders created outside the SDK can carry a quote-denominated requested size.
/// OKX reports the executed size in base currency for either target currency.
pub(super) fn order_size(size: f64, filled: f64, target: &str, price: f64) -> f64 {
    if target == "quote_ccy" {
        if price.is_finite() && price > 0.0 {
            (size / price).max(filled)
        } else {
            filled
        }
    } else {
        size
    }
}
