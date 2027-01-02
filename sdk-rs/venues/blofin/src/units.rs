//! BloFin counts every size in contracts: of a fixed amount of coin on a linear market, of a fixed
//! number of dollars on a coin-margined (inverse) one.
use crate::account::clean;
use safe_cex_engine::model::Market;

/// The dollars one contract is worth, on a coin-margined market only.
pub(crate) fn dollars_per_contract(market: &Market) -> Option<f64> {
    (market.is_inverse == Some(true)).then(|| market.contract_size.unwrap_or(1.0))
}

/// `contracts` in coins. A coin-margined size takes a price for that, and is 0 without one.
pub(crate) fn coins(market: &Market, contracts: f64, price: f64) -> f64 {
    match dollars_per_contract(market) {
        Some(_) if price.is_nan() || price <= 0.0 => 0.0,
        Some(dollars) => contracts * dollars / price,
        None => clean(contracts * market.contract_size.unwrap_or(1.0)),
    }
}
