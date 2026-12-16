//! TS: riskCurrency.ts, with the safe-cex `sizing.ts` conversions it calls and
//! `nativePositionSize.ts`. The quanto `diagnosticConsole.error` calls are dropped.

use safe_cex_num::{
    handle_rounding_error, js_to_fixed, number_from_string, round_to_nearest_multiple_down,
};
use serde::{Deserialize, Serialize};

use crate::types::{Market, Position, is_positive_finite};

/// TS: RiskCurrencyContext. The account facts risk math needs, resolved by the host.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RiskCurrencyContext {
    pub market: Market,
    pub balance_in_quote: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub btc_price: Option<f64>,
}

/// `market.info?.isQuanto`, for truthiness.
pub(crate) fn is_quanto(market: &Market) -> bool {
    market
        .info
        .as_ref()
        .and_then(|info| info.is_quanto)
        .unwrap_or(false)
}

/// `market.contractSize || 1`.
fn contract_size_or_one(market: &Market) -> f64 {
    match market.contract_size {
        Some(size) if size != 0.0 && !size.is_nan() => size,
        _ => 1.0,
    }
}

/// `!price` for an optional number: undefined, 0 or NaN.
fn falsy(value: Option<f64>) -> bool {
    value.is_none_or(|value| value == 0.0 || value.is_nan())
}

fn btc_price_of(ctx: &RiskCurrencyContext) -> Option<f64> {
    if is_quanto(&ctx.market) {
        ctx.btc_price
    } else {
        None
    }
}

/// TS: riskCurrencyOf. Losses are measured in the currency the balance is held in.
pub fn risk_currency_of(ctx: &RiskCurrencyContext) -> String {
    if ctx.balance_in_quote {
        ctx.market.quote.clone()
    } else {
        get_margin_currency(Some(&ctx.market), &ctx.market.quote)
    }
}

/// TS: isRiskCurrencyQuote.
pub fn is_risk_currency_quote(ctx: &RiskCurrencyContext) -> bool {
    ctx.balance_in_quote || (ctx.market.is_inverse != Some(true) && !is_quanto(&ctx.market))
}

/// TS: quoteToRiskCurrency. A quote amount in the risk currency, valued at `price`.
pub fn quote_to_risk_currency(ctx: &RiskCurrencyContext, amount: f64, price: f64) -> f64 {
    if is_risk_currency_quote(ctx) {
        return amount;
    }
    let quote_to_margin = if is_quanto(&ctx.market) {
        btc_price_of(ctx)
    } else {
        Some(price)
    };
    match quote_to_margin {
        Some(divisor) if !falsy(Some(divisor)) => amount / divisor,
        _ => 0.0,
    }
}

/// TS: pnlInRiskCurrency.
pub fn pnl_in_risk_currency(
    ctx: &RiskCurrencyContext,
    native_size: f64,
    entry_price: f64,
    exit_price: f64,
    is_long: bool,
) -> f64 {
    let btc_price = btc_price_of(ctx);
    let pnl = calculate_pnl_in_margin_currency(
        native_size,
        entry_price,
        exit_price,
        is_long,
        &ctx.market,
        btc_price,
    );
    if ctx.balance_in_quote {
        convert_from_margin_to_quote(pnl, &ctx.market, Some(exit_price), btc_price)
    } else {
        pnl
    }
}

/// TS: positionValueInRiskCurrency. Value of a native size at `price` in the risk currency.
pub fn position_value_in_risk_currency(
    ctx: &RiskCurrencyContext,
    native_size: f64,
    price: f64,
) -> f64 {
    let btc_price = btc_price_of(ctx);
    let value = convert_size_to_margin_currency(native_size, &ctx.market, price, btc_price);
    if ctx.balance_in_quote {
        convert_from_margin_to_quote(value, &ctx.market, Some(price), btc_price)
    } else {
        value
    }
}

/// `riskToNativeSize`'s options (`riskInQuote` defaults to false).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RiskToNativeSizeOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk_in_quote: Option<bool>,
}

/// TS: riskToNativeSize. Native size whose loss from entry to stop is `risk`.
pub fn risk_to_native_size(
    ctx: &RiskCurrencyContext,
    risk: f64,
    entry_price: f64,
    stop_price: f64,
    options: &RiskToNativeSizeOptions,
) -> f64 {
    if !is_positive_finite(entry_price) || !is_positive_finite(stop_price) {
        return 0.0;
    }
    let btc_price = btc_price_of(ctx);
    let quanto = is_quanto(&ctx.market);
    if quanto && !btc_price.is_some_and(is_positive_finite) {
        return 0.0;
    }
    let inverse = ctx.market.is_inverse == Some(true);
    // distinct inverse prices can have equal reciprocals: a zero per-unit loss sizes nothing
    let per_unit_loss = if inverse {
        (1.0 / entry_price - 1.0 / stop_price).abs()
    } else {
        (entry_price - stop_price).abs()
    };
    if !is_positive_finite(per_unit_loss) {
        return 0.0;
    }
    // a quote-held balance still loses margin currency: value the quote risk at the stop
    let quote_to_margin = if quanto {
        btc_price.unwrap_or(f64::NAN)
    } else if inverse {
        stop_price
    } else {
        1.0
    };
    let in_quote = ctx.balance_in_quote || options.risk_in_quote == Some(true);
    let risk_in_margin = if in_quote {
        risk / quote_to_margin
    } else {
        risk
    };
    let size = convert_margin_risk_to_native_size(
        risk_in_margin,
        entry_price,
        stop_price,
        &ctx.market,
        btc_price,
    );
    if size.is_finite() && size > 0.0 {
        size
    } else {
        0.0
    }
}

/// TS: getValueSigDigits (math).
fn value_sig_digits(value: f64) -> usize {
    let abs = value.abs();
    if abs == 0.0 {
        1
    } else if abs >= 1000.0 {
        2
    } else if abs >= 10.0 {
        3
    } else if abs >= 1.0 {
        4
    } else if abs >= 0.0001 {
        5
    } else if abs >= 0.00001 {
        6
    } else if abs >= 0.000001 {
        7
    } else if abs >= 0.0000001 {
        8
    } else if abs >= 0.00000001 {
        9
    } else if abs >= 0.000000001 {
        10
    } else if abs >= 0.0000000001 {
        11
    } else {
        12
    }
}

/// TS: roundToDefaultPrecision (math), at its default offset of 0.
fn round_to_default_precision(value: f64) -> f64 {
    if value.is_nan() {
        return 0.0;
    }
    number_from_string(
        &js_to_fixed(value, value_sig_digits(value) as f64).expect("digits are in 0..=100"),
    )
}

/// TS: convertFromNativeSizeToQuote (sizing).
pub(crate) fn convert_from_native_size_to_quote(size: f64, market: &Market, price: f64) -> f64 {
    let contract_size = contract_size_or_one(market);
    // inverse are already sized in quote
    if market.is_inverse == Some(true) {
        return round_to_default_precision(size * contract_size);
    }
    let base_size = size * contract_size;
    round_to_default_precision(base_size * price)
}

/// TS: convertFromNativeSizeToBase (sizing).
pub(crate) fn convert_from_native_size_to_base(size: f64, market: &Market, price: f64) -> f64 {
    let contract_size = contract_size_or_one(market);
    // linear are already sized in base
    if market.is_inverse != Some(true) {
        return round_to_default_precision(size * contract_size);
    }
    let quote_size = size * contract_size;
    round_to_default_precision(quote_size / price)
}

/// TS: convertSizeToMarginCurrency (sizing).
pub(crate) fn convert_size_to_margin_currency(
    size: f64,
    market: &Market,
    price: f64,
    btc_price: Option<f64>,
) -> f64 {
    if is_quanto(market) {
        let Some(btc_price) = btc_price.filter(|btc| !falsy(Some(*btc))) else {
            return 0.0;
        };
        let size_in_usd = convert_from_native_size_to_quote(size, market, price);
        return handle_rounding_error(size_in_usd / btc_price);
    }
    if market.is_inverse == Some(true) {
        convert_from_native_size_to_base(size, market, price)
    } else {
        convert_from_native_size_to_quote(size, market, price)
    }
}

/// TS: convertFromMarginToQuote (sizing).
pub(crate) fn convert_from_margin_to_quote(
    margin: f64,
    market: &Market,
    price: Option<f64>,
    btc_price: Option<f64>,
) -> f64 {
    if is_quanto(market) {
        let Some(btc_price) = btc_price.filter(|btc| !falsy(Some(*btc))) else {
            return 0.0;
        };
        return handle_rounding_error(margin * btc_price);
    }
    if market.is_inverse == Some(true) {
        let Some(price) = price.filter(|price| !falsy(Some(*price))) else {
            return 0.0;
        };
        return handle_rounding_error(margin * price);
    }
    // linear already margined in quote
    margin
}

/// TS: getMarginCurrency (sizing).
pub(crate) fn get_margin_currency(market: Option<&Market>, fallback: &str) -> String {
    if market.is_some_and(is_quanto) {
        return "BTC".to_owned();
    }
    if market.is_some_and(|market| market.is_spot == Some(true)) {
        return String::new();
    }
    let units = market.map(|market| {
        if market.is_inverse == Some(true) {
            &market.base
        } else {
            &market.quote
        }
    });
    match units {
        Some(units) if !units.is_empty() => units.clone(),
        _ => fallback.to_owned(),
    }
}

/// TS: calculatePnlInMarginCurrency (sizing). Computed directly: differencing two rounded
/// position values loses small inverse PnL entirely.
pub(crate) fn calculate_pnl_in_margin_currency(
    size: f64,
    entry_price: f64,
    exit_price: f64,
    is_long: bool,
    market: &Market,
    btc_price: Option<f64>,
) -> f64 {
    let units = size * contract_size_or_one(market);
    let long_pnl = if is_quanto(market) {
        let Some(btc_price) = btc_price.filter(|btc| !falsy(Some(*btc))) else {
            return 0.0;
        };
        (units * (exit_price - entry_price)) / btc_price
    } else if market.is_inverse == Some(true) {
        units * (1.0 / entry_price - 1.0 / exit_price)
    } else {
        units * (exit_price - entry_price)
    };
    handle_rounding_error(if is_long { long_pnl } else { -long_pnl })
}

/// TS: convertMarginRiskToNativeSize (sizing). Floored to the lot step.
pub(crate) fn convert_margin_risk_to_native_size(
    risk: f64,
    entry_price: f64,
    stop_price: f64,
    market: &Market,
    btc_price: Option<f64>,
) -> f64 {
    let contract_size = contract_size_or_one(market);
    let raw_native = if market.is_inverse == Some(true) {
        let loss_per_quote_unit = (1.0 / entry_price - 1.0 / stop_price).abs();
        risk / loss_per_quote_unit / contract_size
    } else {
        let risk_in_quote =
            convert_from_margin_to_quote(risk, market, Some(entry_price), btc_price);
        risk_in_quote / (entry_price - stop_price).abs() / contract_size
    };
    round_to_nearest_multiple_down(raw_native, market.precision.amount)
}

/// TS: nativePositionSize (safe-cex). Coherent native evidence, else derived; conflicting or
/// unavailable evidence is unknown (`None`). Rounding belongs to the caller.
pub fn native_position_size(position: &Position, market: &Market) -> Option<f64> {
    let contract_size = market
        .contract_size
        .map_or(1.0, |size| if size == 0.0 { 1.0 } else { size });
    if !contract_size.is_finite() || contract_size <= 0.0 {
        return None;
    }
    let source = if market.is_inverse == Some(true) {
        position.notional
    } else {
        Some(position.contracts)
    };
    let derived = source
        .filter(|source| source.is_finite())
        .map(|source| source.abs() / contract_size)
        .filter(|derived| derived.is_finite());
    let Some(native) = position
        .extra
        .as_ref()
        .and_then(|extra| extra.contracts_native)
    else {
        return derived;
    };
    if !native.is_finite() {
        return None;
    }
    let amount = native.abs();
    // arithmetic roundoff only, never a quantity or lot-sized discrepancy
    if let Some(derived) = derived
        && (amount - derived).abs() > f64::EPSILON * amount * 8.0
    {
        return None;
    }
    Some(amount)
}
