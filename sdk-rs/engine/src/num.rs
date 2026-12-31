//! Precision helpers for venue numbers.

pub use safe_cex_position_math::{
    NativeSizeInputs, NativeSizeMarket, calculate_position_account_leverage,
    calculate_total_account_leverage, calculate_total_notional, native_position_size,
};

/// Venue metadata is untrusted; `f64::clamp` panics on unordered bounds.
pub fn clamp_leverage(value: f64, min: f64, max: f64) -> Result<f64, &'static str> {
    if !value.is_finite() || value <= 0.0 {
        return Err("Invalid leverage");
    }
    if !min.is_finite() || !max.is_finite() || min <= 0.0 || min > max {
        return Err("Invalid market leverage limits");
    }
    Ok(value.clamp(min, max))
}

/// Parse a venue numeric string; malformed input reads as 0 rather than NaN so
/// it can never poison store arithmetic.
pub fn parse(text: &str) -> f64 {
    parse_decimal(text).unwrap_or(0.0)
}

/// A finite decimal string, as JavaScript's `Number` reads it after trimming;
/// `None` for blank, malformed or non-finite text.
pub fn parse_decimal(text: &str) -> Option<f64> {
    short_decimal(text)
        .or_else(|| text.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
}

// Up to 15 digits keep the mantissa and the power of ten exact in f64, so one
// division rounds the same rational as the general parser, only faster.
fn short_decimal(text: &str) -> Option<f64> {
    const POWERS: [f64; 16] = [
        1.0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15,
    ];
    let bytes = text.as_bytes();
    let negative = bytes.first() == Some(&b'-');
    let digits = if negative { &bytes[1..] } else { bytes };
    if digits.len() > 16 {
        return None;
    }
    let (mut mantissa, mut count, mut point) = (0u64, 0usize, None);
    for (index, &byte) in digits.iter().enumerate() {
        if byte.is_ascii_digit() {
            mantissa = mantissa * 10 + u64::from(byte - b'0');
            count += 1;
        } else if byte == b'.' && point.is_none() {
            point = Some(index);
        } else {
            return None;
        }
    }
    if count == 0 || count > 15 {
        return None;
    }
    let scale = point.map_or(0, |index| digits.len() - index - 1);
    let value = mantissa as f64 / POWERS[scale];
    Some(if negative { -value } else { value })
}

/// Digits after the decimal point in the shortest representation of `step`.
pub fn decimals(step: f64) -> u32 {
    if step.fract() == 0.0 {
        return 0;
    }
    let text = step.to_string();
    text.find('.')
        .map_or(0, |dot| (text.len() - dot - 1) as u32)
}

/// Round half up (toward +inf), the rounding venues and the TS SDK expect.
pub fn round_half_up(value: f64) -> f64 {
    (value + 0.5).floor()
}

/// Existing TS safe-math subtraction, rounded to the larger input decimal
/// count. Callers handling untrusted values must validate inputs and output.
pub fn decimal_subtract(a: f64, b: f64) -> f64 {
    let factor = 10f64.powi(decimals(a).max(decimals(b)) as i32);
    round_half_up((a - b) * factor) / factor
}

/// Fifteen significant digits using the established native wire conversion.
/// Financial callers must validate both the input and the rounded result.
pub fn significant15(value: f64) -> f64 {
    format!("{value:.14e}").parse().unwrap_or(value)
}

/// Existing decimal-factor conversion, distinct from formatting-based rounding.
/// Financial preparation validates its input and result at the execution boundary.
pub fn significant15_scaled(value: f64) -> f64 {
    if value == 0.0 || !value.is_finite() {
        return value;
    }
    let factor = 10f64.powi(14 - value.abs().log10().floor() as i32);
    (value * factor).round() / factor
}

/// Capped native decimal subtraction with Rust's away-from-zero tie policy.
pub fn decimal_subtract_capped20(a: f64, b: f64) -> f64 {
    let digits = decimals(a).max(decimals(b)).min(20);
    let factor = 10f64.powi(digits as i32);
    ((a - b) * factor).round() / factor
}

/// Round `value` to the nearest multiple of `step`, then trim float noise to
/// the step's decimal places.
pub fn adjust(value: f64, step: f64) -> f64 {
    if step <= 0.0 || !step.is_finite() {
        return value;
    }
    let multiplier = 1.0 / step;
    let adjusted = round_half_up(value * multiplier) / multiplier;
    let factor = 10f64.powi(decimals(step) as i32);
    round_half_up(adjusted * factor) / factor
}

/// Quotients this close to a whole number (relative) are float noise, as in the TS
/// `roundToNearestMultipleDown`, so both round the same size to the same step.
const QUOTIENT_EPSILON: f64 = 1e-12;

/// Round `value` down to a multiple of `step`. A value within float noise of a
/// multiple is that multiple: `0.1 + 0.2` holds three steps of 0.1, not two or four.
pub fn floor_to_step(value: f64, step: f64) -> f64 {
    if step <= 0.0 || !step.is_finite() || !value.is_finite() {
        return value;
    }
    adjust(whole_steps(value, step) * step, step)
}

/// Whether `value` is a multiple of `step`, float noise aside.
pub fn on_step(value: f64, step: f64) -> bool {
    let quotient = value / step;
    (quotient - quotient.round()).abs() <= quotient.abs().max(1.0) * QUOTIENT_EPSILON
}

fn whole_steps(value: f64, step: f64) -> f64 {
    let quotient = value / step;
    if on_step(value, step) {
        quotient.round()
    } else {
        quotient.floor()
    }
}

/// `amount`, already on `step`, as native orders of at most `max`: equal lots, then the
/// remainder. The lots add up to exactly `amount`. Steps that do not divide evenly go one
/// each to the first lots, and a remainder below `min` is spread over the lots instead.
/// `None` when `max` holds no whole step or more than `most` equal lots would be needed.
pub fn split_lots(amount: f64, max: f64, min: f64, step: f64, most: usize) -> Option<Vec<f64>> {
    if amount <= max {
        return Some(vec![amount]);
    }
    if !amount.is_finite() || !step.is_finite() || step <= 0.0 || max.is_nan() {
        return None;
    }
    let total = (amount / step).round();
    let largest = whole_steps(max, step);
    if largest < 1.0 {
        return None;
    }
    if total <= largest {
        return Some(vec![amount]);
    }
    let lots = (total / largest).ceil();
    if lots > most as f64 {
        return None;
    }
    let mut rest = total % largest;
    if rest * step < min * (1.0 - QUOTIENT_EPSILON) {
        rest = 0.0;
    }
    let even = ((total - rest) / lots).floor();
    let extra = total - rest - even * lots;
    let mut sizes: Vec<f64> = (0..lots as usize)
        .map(|index| even + f64::from(u8::from((index as f64) < extra)))
        .collect();
    if rest > 0.0 {
        sizes.push(rest);
    }
    Some(sizes.into_iter().map(|n| adjust(n * step, step)).collect())
}

/// Render a number for a request parameter: shortest round-trip digits, never
/// exponent notation.
pub fn format(value: f64) -> String {
    let text = value.to_string();
    if text.contains('e') {
        format!("{value:.12}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned()
    } else {
        text
    }
}

/// An amend's size is the order's new total; a replacement order carries what is
/// left of it. The page sends filled plus the edited remaining.
pub fn left_of_total(total: f64, filled: f64) -> Result<f64, String> {
    if filled > 0.0 && total <= filled {
        return Err(format!(
            "Amended size must exceed the {filled} already filled"
        ));
    }
    Ok((total - filled.max(0.0)).max(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flooring_never_exceeds_the_value_and_ignores_float_noise() {
        assert_eq!(floor_to_step(150.0 / 100.0, 1.0), 1.0);
        assert_eq!(floor_to_step(0.1 + 0.2, 0.1), 0.3);
        assert_eq!(floor_to_step(0.3, 0.1), 0.3, "0.3 / 0.1 is just below 3");
        assert_eq!(floor_to_step(0.29999999, 0.1), 0.2);
        assert_eq!(floor_to_step(0.35, 0.1), 0.3);
        assert_eq!(floor_to_step(0.0006, 0.001), 0.0);
        assert_eq!(floor_to_step(1e6 + 0.0015, 0.001), 1e6 + 0.001);
        assert_eq!(floor_to_step(0.0, 0.1), 0.0);
        assert_eq!(floor_to_step(5.5, 0.0), 5.5);
        for step in [1e-8, 0.0001, 0.001, 0.01, 0.1, 0.5, 1.0, 5.0, 10.0, 1000.0] {
            for n in 1..2000 {
                let exact = f64::from(n) * step;
                let clean = adjust(exact, step);
                for value in [exact, exact.next_down(), exact.next_up()] {
                    assert_eq!(floor_to_step(value, step), clean, "{value} at {step}");
                }
                let between = exact + step * 0.9;
                assert_eq!(floor_to_step(between, step), clean, "{between} at {step}");
                assert_eq!(
                    floor_to_step(clean, step),
                    clean,
                    "flooring twice changes nothing"
                );
            }
        }
    }

    #[test]
    fn split_lots_add_up_to_the_order() {
        let split = |amount, max, min, step| split_lots(amount, max, min, step, 10_000);
        assert_eq!(
            split(250.0, 100.0, 1.0, 1.0),
            Some(vec![67.0, 67.0, 66.0, 50.0])
        );
        assert_eq!(split(200.0, 100.0, 1.0, 1.0), Some(vec![100.0, 100.0]));
        assert_eq!(split(100.0, 100.0, 1.0, 1.0), Some(vec![100.0]));
        assert_eq!(split(5.0, f64::INFINITY, 1.0, 1.0), Some(vec![5.0]));
        assert_eq!(
            split(201.0, 100.0, 5.0, 1.0),
            Some(vec![67.0, 67.0, 67.0]),
            "a remainder of 1 is below the minimum of 5"
        );
        assert_eq!(
            split(10.0, 3.5, 1.0, 1.0),
            Some(vec![3.0, 2.0, 2.0, 2.0, 1.0])
        );
        assert_eq!(split(10.0, 0.5, 0.0, 1.0), None);
        assert_eq!(split_lots(30.0, 1.0, 0.0, 1.0, 10), None);
        for step in [0.001, 0.01, 0.5, 1.0, 10.0] {
            for max in [1u32, 2, 3, 7, 50, 333] {
                for total in 1..900u32 {
                    for min in [0u32, 1, 3] {
                        let (amount, cap) = (
                            adjust(f64::from(total) * step, step),
                            adjust(f64::from(max) * step, step),
                        );
                        let lots = split(amount, cap, f64::from(min) * step, step).unwrap();
                        let ticks: Vec<_> = lots.iter().map(|lot| (lot / step).round()).collect();
                        let of = format!("{total} by {max}, min {min}, step {step}: {lots:?}");
                        assert_eq!(ticks.iter().sum::<f64>(), f64::from(total), "{of}");
                        assert!(
                            ticks.iter().all(|t| *t >= 1.0 && *t <= f64::from(max)),
                            "{of}"
                        );
                        if max >= 2 * min {
                            let least = f64::from(min.min(total));
                            assert!(ticks.iter().all(|t| *t >= least), "{of}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn an_amended_total_leaves_what_is_unfilled() {
        assert_eq!(left_of_total(10.0, 4.0), Ok(6.0));
        assert_eq!(left_of_total(3.0, 0.0), Ok(3.0));
        assert!(left_of_total(4.0, 4.0).is_err());
    }

    #[test]
    fn leverage_bounds_cannot_panic_or_produce_invalid_writes() {
        assert_eq!(clamp_leverage(5.0, 1.0, 20.0), Ok(5.0));
        assert_eq!(clamp_leverage(25.0, 1.0, 20.0), Ok(20.0));
        assert_eq!(clamp_leverage(0.5, 1.0, 20.0), Ok(1.0));
        for (min, max) in [
            (1.0, 0.0),
            (20.0, 1.0),
            (0.0, 20.0),
            (f64::NAN, 20.0),
            (1.0, f64::NAN),
            (1.0, f64::INFINITY),
        ] {
            assert!(clamp_leverage(5.0, min, max).is_err());
        }
        for value in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(clamp_leverage(value, 1.0, 20.0).is_err());
        }
    }

    #[test]
    fn adjusts_to_step_without_float_noise() {
        assert_eq!(adjust(0.123456, 0.001), 0.123);
        assert_eq!(adjust(27123.456, 0.1), 27123.5);
        assert_eq!(adjust(3.0, 1.0), 3.0);
        assert_eq!(adjust(0.000_123_7, 0.000_001), 0.000_124);
        assert_eq!(decimals(0.000_000_01), 8);
        assert_eq!(decimals(10.0), 0);
    }

    #[test]
    fn formats_without_exponents() {
        assert_eq!(format(0.000_000_1), "0.0000001");
        assert_eq!(format(27123.5), "27123.5");
        assert_eq!(format(5.0), "5");
        assert_eq!(parse("not a number"), 0.0);
    }

    #[test]
    fn short_decimals_match_the_general_parser() {
        let general = |text: &str| text.parse::<f64>().ok().filter(|v| v.is_finite());
        for text in [
            "0",
            "-0",
            ".1",
            "-.5",
            "1.",
            "0.3",
            "000001.001",
            "0.000009999999999999999",
            "123456789012345",
            "1234567890.12345",
            "999999999999999.",
            "9007199254740991",
            "9007199254740992",
            "1792428168600",
            "81999.7",
            "-0.00000000000000123456789",
            "1e-23",
            "1.234e10",
            "+1",
            "NaN",
            "inf",
            "1e400",
            "",
            "-",
            ".",
            "-.",
            "--1",
            "1.2.3",
            "1e",
            "abc",
        ] {
            assert_eq!(
                parse_decimal(text).map(f64::to_bits),
                general(text).map(f64::to_bits),
                "{text}"
            );
        }
        for value in [1, 7, 999, 123456789, 9007199254740991u64] {
            for scale in 0..=22 {
                let text = if scale == 0 {
                    value.to_string()
                } else {
                    format!("0.{value:0width$}", width = scale)
                };
                assert_eq!(
                    parse_decimal(&text).map(f64::to_bits),
                    general(&text).map(f64::to_bits),
                    "{text}"
                );
            }
        }
        assert_eq!(parse_decimal(" 2.5 "), Some(2.5));
    }
}
