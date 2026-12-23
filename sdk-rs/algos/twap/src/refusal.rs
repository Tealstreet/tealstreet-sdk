//! The start refusal with its numbers, native only: mobile and other DELEGATED clients see
//! nothing but the server's text (TEAL-121). The same sentence as safe-cex's
//! `twapSliceMinimumError`; `fixtures/twap-slice-refusals.json` holds both to it.

use crate::types::TwapOptions;

/// The market facts a refusal needs to name amounts in coin and what they are worth.
#[derive(Clone, Debug, PartialEq)]
pub struct RefusalMarket {
    pub contract: Option<f64>,
    /// `OrderMinimum::contracts`: amounts count contracts. False on Bitrue, WEEX and Coinbase
    /// perps, whose amounts are in coin whatever `contract` says.
    pub contracts: bool,
    pub inverse: bool,
    pub quote: String,
    /// The last price; 0 when there is none.
    pub price: f64,
}

fn positive(value: f64) -> Option<f64> {
    (value.is_finite() && value > 0.0).then_some(value)
}

/// At most 12 decimals, without float noise or trailing zeros.
fn amount(value: f64) -> String {
    let text = format!("{value:.12}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// `Intl.NumberFormat('en-US')` with fixed `digits`: thousands commas, ties rounded up.
fn grouped(value: f64, digits: usize) -> String {
    let text = format!("{:.digits$}", value.next_up());
    let (whole, fraction) = text.split_once('.').unwrap_or((&text, ""));
    let mut out = String::new();
    for (index, digit) in whole.chars().enumerate() {
        if index > 0 && (whole.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out.push('.');
    out + fraction
}

fn worth(value: f64, quote: &str) -> String {
    // `isUsdLikeCurrency` is case-sensitive; `getCurrencySigDigits` is not.
    let usd = |quote: &str| {
        matches!(
            quote,
            "USD" | "USDT" | "BUSD" | "USDC" | "FDUSD" | "USDY" | "USDD" | "USDP"
        )
    };
    if usd(quote) {
        return if value < 0.01 {
            "less than $0.01".to_owned()
        } else {
            format!("about ${}", grouped(value, 2))
        };
    }
    let digits = match quote.to_uppercase().as_str() {
        "BTC" | "XBT" => 6,
        upper if usd(upper) => 2,
        _ => 4,
    };
    format!("about {} {quote}", grouped(value, digits))
}

/// Why the plan cannot place, after `TWAP <symbol> rejected: `. `minimum` already covers `step`.
pub fn slice_minimum(
    options: &TwapOptions,
    step: f64,
    minimum: f64,
    market: Option<RefusalMarket>,
) -> String {
    let count = options.orders_count;
    let split = count >= 2;
    let contract = market
        .as_ref()
        .filter(|market| market.contracts)
        .and_then(|market| positive(market.contract?))
        .unwrap_or(1.0);
    let coins = match &market {
        Some(market) if !market.inverse => contract,
        _ => 1.0,
    };
    let display = |value: f64| amount(value * coins);
    let steps = |value: f64| {
        if step > 0.0 {
            (value / step - 1e-9).ceil() * step
        } else {
            value
        }
    };
    let sendable = steps(minimum);
    let skew = 1.0 - options.randomness_percentage.clamp(0.0, 100.0) / 100.0;
    let average = options.size / f64::from(count);
    let smallest = if split { average * skew } else { options.size };

    let mut fundable = (options.size * skew / sendable + 1e-9).floor();
    if fundable < 1.0 && options.size / sendable + 1e-9 >= 1.0 {
        fundable = 1.0;
    }
    let advice = if skew == 0.0 && split {
        if fundable == 1.0 {
            "use 1 slice or reduce randomness".to_owned()
        } else {
            format!(
                "use 1 slice with a total size of at least {}",
                display(sendable)
            )
        }
    } else if fundable >= 2.0 {
        format!("use at most {fundable} slices or a larger size")
    } else if fundable == 1.0 {
        "use 1 slice or a larger size".to_owned()
    } else {
        let total = steps(sendable * f64::from(count) / if split { skew } else { 1.0 });
        let noun = if count == 1 { "slice" } else { "slices" };
        format!(
            "use a total size of at least {} for {count} {noun}",
            display(total)
        )
    };
    let slice = if skew < 1.0 && split {
        "the smallest slice could be"
    } else {
        "each slice would be"
    };
    let refusal = format!(
        "{slice} {}, below the minimum {}; {advice}",
        display(smallest),
        display(sendable)
    );
    let Some((market, price)) =
        market.and_then(|market| positive(market.price).map(|price| (market, price)))
    else {
        return refusal;
    };
    let value = |size: f64| size * contract * if market.inverse { 1.0 } else { price };
    format!(
        "{refusal}. Slices average {}; the minimum is {}",
        worth(value(average), &market.quote),
        worth(value(sendable), &market.quote)
    )
}
