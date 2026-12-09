/// Display the shortest decimal market step exactly, never its contract multiplier.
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
