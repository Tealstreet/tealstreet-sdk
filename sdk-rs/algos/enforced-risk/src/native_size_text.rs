//! TS: `nativeSizeText.ts` of the web app. The one place a size becomes text a trader reads in an Auto SL message.

use safe_cex_num::ccxt_precision::count_decimals;
use safe_cex_num::{js_number_string, js_to_precision, number_from_string};

use crate::currency::is_quanto;
use crate::types::Market;

/// TS: nativeSizeText. A native (contract) size in the unit the size field shows: the coin, or the quote currency on
/// an inverse market ("0.02 BTC", "1,000 USD"). A quanto contract is not an amount of its coin, so it stays contracts.
pub fn native_size_text(size: f64, market: &Market) -> String {
    let (value, unit) = if is_quanto(market) {
        (size, "Contracts")
    } else {
        let contract = market.contract_size.filter(|size| *size != 0.0);
        let value = size * contract.unwrap_or(1.0);
        let unit = match market.is_inverse {
            Some(true) => &market.quote,
            _ => &market.base,
        };
        (without_float_noise(value), unit.as_str())
    };
    if !value.is_finite() {
        return "—".to_owned();
    }
    format!("{} {unit}", grouped(value))
}

fn without_float_noise(value: f64) -> f64 {
    js_to_precision(value, 12.0).map_or(value, |digits| number_from_string(&digits))
}

/// TS: `formatValue` with as many decimals as `value` has: thousands grouped, and no sign on zero.
fn grouped(value: f64) -> String {
    let decimals = count_decimals(Some(js_number_string(value).into())).min(20.0) as usize;
    let digits = format!("{:.decimals$}", value.abs());
    let (whole, fraction) = digits
        .split_once('.')
        .map_or((digits.as_str(), None), |(whole, rest)| (whole, Some(rest)));
    let mut text = String::new();
    if value < 0.0 && digits.contains(|digit: char| ('1'..='9').contains(&digit)) {
        text.push('-');
    }
    for (index, digit) in whole.chars().enumerate() {
        if index > 0 && (whole.len() - index) % 3 == 0 {
            text.push(',');
        }
        text.push(digit);
    }
    if let Some(fraction) = fraction {
        text.push('.');
        text.push_str(fraction);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{MarketInfo, Precision};

    fn market(contract_size: Option<f64>) -> Market {
        Market {
            symbol: "BTCUSDT".into(),
            base: "BTC".into(),
            quote: "USDT".into(),
            precision: Precision {
                amount: 1.0,
                price: 0.1,
            },
            contract_size,
            is_inverse: None,
            is_spot: None,
            option: None,
            info: None,
            taker_fee: None,
        }
    }

    #[test]
    fn a_size_is_shown_in_coins() {
        let shown = |size, contract| native_size_text(size, &market(contract));
        assert_eq!(shown(20.0, Some(0.001)), "0.02 BTC");
        assert_eq!(shown(3.0, Some(0.1)), "0.3 BTC", "without float noise");
        assert_eq!(shown(1.0, Some(1e-7)), "0.0000001 BTC");
        assert_eq!(shown(1_234_567.0, Some(1.0)), "1,234,567 BTC");
        assert_eq!(shown(12_345.0, Some(0.1)), "1,234.5 BTC");
        assert_eq!(shown(0.5, None), "0.5 BTC");
        assert_eq!(shown(0.5, Some(0.0)), "0.5 BTC");
        assert_eq!(shown(-0.0, None), "0 BTC");
        assert_eq!(shown(f64::NAN, None), "—");
    }

    #[test]
    fn an_inverse_size_is_shown_in_the_quote_currency_and_a_quanto_one_in_contracts() {
        let inverse = Market {
            is_inverse: Some(true),
            quote: "USD".into(),
            ..market(Some(100.0))
        };
        assert_eq!(native_size_text(10.0, &inverse), "1,000 USD");
        let quanto = Market {
            info: Some(MarketInfo {
                is_quanto: Some(true),
            }),
            ..market(Some(0.001))
        };
        assert_eq!(native_size_text(20.0, &quanto), "20 Contracts");
    }
}
