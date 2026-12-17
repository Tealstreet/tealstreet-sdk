//! Step rounding from `@tealstreet/math`, each result passed through `handleRoundingError`.

use crate::{handle_rounding_error, math_max, math_round};

/// TS: roundToNearestMultiple (packages/math/src/roundToNearestMultiple.ts).
pub fn round_to_nearest_multiple(n: f64, m: f64) -> f64 {
    handle_rounding_error(math_round(n / m) * m)
}

/// TS: roundToNearestMultipleDown (packages/math/src/roundToNearestMultiple.ts).
/// Floors to a multiple, except a quotient within a relative 1e-12 of an integer is that integer.
pub fn round_to_nearest_multiple_down(n: f64, m: f64) -> f64 {
    let quotient = n / m;
    let nearest = math_round(quotient);
    let exact = (quotient - nearest).abs() <= math_max(1.0, quotient.abs()) * 1e-12;
    handle_rounding_error((if exact { nearest } else { quotient.floor() }) * m)
}

/// TS: roundDownToMultiple (packages/math/src/roundDownToMultiple.ts), absolute m / 100000 slack.
pub fn round_down_to_multiple(n: f64, m: f64) -> f64 {
    handle_rounding_error(((n + m / 100000.0) / m).floor() * m)
}

/// TS: roundUpToMultiple (packages/math/src/roundUpToMultiple.ts).
pub fn round_up_to_multiple(n: f64, m: f64) -> f64 {
    handle_rounding_error((n / m).ceil() * m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_rounds_halves_up_and_trims_float_noise() {
        assert_eq!(round_to_nearest_multiple(11.0, 3.0), 12.0);
        assert_eq!(round_to_nearest_multiple(-10.0, 3.0), -9.0);
        assert_eq!(round_to_nearest_multiple(2.5, 1.0), 3.0);
        assert_eq!(round_to_nearest_multiple(0.125, 0.01), 0.13);
        assert_eq!(round_to_nearest_multiple(f64::NAN, 1.0), 0.0);
    }

    #[test]
    fn nearest_down_treats_a_noisy_exact_multiple_as_exact() {
        assert_eq!(round_to_nearest_multiple_down(0.3, 0.1), 0.3);
        assert_eq!(round_to_nearest_multiple_down(0.29, 0.01), 0.29);
        assert_eq!(round_to_nearest_multiple_down(0.35, 0.1), 0.3);
        assert_eq!(round_to_nearest_multiple_down(0.29999999, 0.1), 0.2);
    }

    #[test]
    fn down_and_up_snap_to_the_step() {
        assert_eq!(round_down_to_multiple(0.29999999, 0.1), 0.3);
        assert_eq!(round_down_to_multiple(0.35, 0.1), 0.3);
        assert_eq!(round_up_to_multiple(0.31, 0.1), 0.4);
        assert_eq!(round_up_to_multiple(0.3, 0.1), 0.3);
        assert_eq!(round_up_to_multiple(-0.31, 0.1), -0.3);
    }
}
