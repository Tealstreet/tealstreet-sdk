use safe_cex_engine::model::Market;
use safe_cex_engine::num::significant15;
use safe_cex_engine::order_minimum::OrderMinimum;

/// How a job's order-unit sizes read in the market's coin, as positions already do.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CoinSize {
    /// Coins in one order unit; `None` where orders are sized in the coin.
    per_unit: Option<f64>,
    /// Inverse sizes are converted at a price and never end, so they are rounded.
    rounded: bool,
    pub decimals: u32,
}

impl CoinSize {
    /// `minimum` says what the venue's order amounts count (`Venue::order_minimum`): the
    /// contract size alone does not (Bitrue publishes one, yet its orders are in the coin).
    /// `None` when an inverse size has no price to convert at, or a step is unreadable.
    pub fn of(market: &Market, minimum: OrderMinimum, price: Option<f64>) -> Option<Self> {
        if !minimum.contracts {
            return Some(Self {
                per_unit: None,
                rounded: false,
                decimals: decimals(market.precision.amount)?,
            });
        }
        let contract = market
            .contract_size
            .filter(|size| size.is_finite() && *size > 0.0)
            .unwrap_or(1.0);
        if market.is_inverse == Some(true) {
            // A contract is worth `contract` of the quote currency.
            let per_unit = contract / price.filter(|p| p.is_finite() && *p > 0.0)?;
            return Some(Self {
                per_unit: Some(per_unit),
                rounded: true,
                decimals: covering_decimals(minimum.step * per_unit)?,
            });
        }
        Some(Self {
            per_unit: (contract != 1.0).then_some(contract),
            rounded: false,
            decimals: decimals(significant15(minimum.step * contract))?,
        })
    }

    pub fn coins(&self, units: f64) -> f64 {
        let Some(per_unit) = self.per_unit else {
            return units;
        };
        let coins = units * per_unit;
        if self.rounded {
            let factor = 10f64.powi(self.decimals as i32);
            (coins * factor).round() / factor
        } else {
            significant15(coins)
        }
    }
}

/// The fewest decimals at which one `step` still shows.
fn covering_decimals(step: f64) -> Option<u32> {
    if !step.is_finite() || step <= 0.0 {
        return None;
    }
    (0..=12).find(|digits| step * 10f64.powi(*digits as i32) >= 1.0 - 1e-9)
}

/// Display the shortest decimal step exactly.
pub(crate) fn decimals(step: f64) -> Option<u32> {
    if !step.is_finite() || step <= 0.0 {
        return None;
    }
    decimal_scale(&step.to_string())
}

fn decimal_scale(text: &str) -> Option<u32> {
    let (mantissa, exponent) = match text.split_once('e') {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().ok()?),
        None => (text, 0),
    };
    let fraction = mantissa.split_once('.').map_or(0, |(_, tail)| tail.len());
    let digits = (fraction as i32 - exponent).max(0) as u32;
    (digits <= 12).then_some(digits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placement_precision_preserves_fractional_steps() {
        for (step, expected) in [
            (0.25, 2),
            (0.00001, 5),
            (0.000000001, 9),
            (100.0, 0),
            (0.123456789, 9),
            (1.00000001, 8),
            (123456.789, 3),
            (0.000000000001, 12),
        ] {
            assert_eq!(decimals(step), Some(expected), "{step}");
        }
        for invalid in [0.0, -1.0, f64::NAN, f64::INFINITY, 1e-13] {
            assert_eq!(decimals(invalid), None);
        }
    }

    #[test]
    fn scientific_steps_account_for_the_exponent() {
        assert_eq!(decimal_scale("1e-9"), Some(9));
        assert_eq!(decimal_scale("1.25e-3"), Some(5));
        assert_eq!(decimal_scale("1.25e3"), Some(0));
        assert_eq!(decimal_scale("1e-13"), None);
    }
}
