//! The number semantics the TypeScript policy relies on, so a port reads the same bits.
//! `f64::max`/`min`/`round` differ from the oracle on NaN, signed zero and negative halves;
//! every module calls these instead.

/// `Math.max`: NaN wins, and +0 beats -0.
pub fn max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        return f64::NAN;
    }
    if a == b {
        return if a.is_sign_negative() { b } else { a };
    }
    if a > b { a } else { b }
}

/// `Math.min`: NaN wins, and -0 beats +0.
pub fn min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        return f64::NAN;
    }
    if a == b {
        return if a.is_sign_negative() { a } else { b };
    }
    if a < b { a } else { b }
}

/// `Math.max(...values)`: -Infinity when empty.
pub fn max_of<I: IntoIterator<Item = f64>>(values: I) -> f64 {
    values.into_iter().fold(f64::NEG_INFINITY, max)
}

/// `Math.min(...values)`: Infinity when empty.
pub fn min_of<I: IntoIterator<Item = f64>>(values: I) -> f64 {
    values.into_iter().fold(f64::INFINITY, min)
}

/// `Math.round`: halves go toward +Infinity, and a negative input that rounds to zero is -0.
pub fn round(x: f64) -> f64 {
    if !x.is_finite() || x == 0.0 {
        return x;
    }
    let floor = x.floor();
    let rounded = if x - floor >= 0.5 { floor + 1.0 } else { floor };
    if rounded == 0.0 && x < 0.0 {
        -0.0
    } else {
        rounded
    }
}

pub fn is_positive_finite(x: f64) -> bool {
    x.is_finite() && x > 0.0
}

/// `handleRoundingError`: `parseFloat(x.toFixed(10))`, with NaN read as 0.
pub fn handle_rounding_error(x: f64) -> f64 {
    if x.is_nan() {
        return 0.0;
    }
    parse_number(&to_fixed(x, 10))
}

pub fn round_to_nearest_multiple(n: f64, m: f64) -> f64 {
    handle_rounding_error(round(n / m) * m)
}

/// Floors to a multiple, except a quotient within a relative 1e-12 of an integer is that integer.
pub fn round_to_nearest_multiple_down(n: f64, m: f64) -> f64 {
    let quotient = n / m;
    let nearest = round(quotient);
    let exact = (quotient - nearest).abs() <= max(1.0, quotient.abs()) * 1e-12;
    handle_rounding_error((if exact { nearest } else { quotient.floor() }) * m)
}

pub fn round_down_to_multiple(n: f64, m: f64) -> f64 {
    handle_rounding_error(((n + m / 100000.0) / m).floor() * m)
}

pub fn round_up_to_multiple(n: f64, m: f64) -> f64 {
    handle_rounding_error((n / m).ceil() * m)
}

/// `Number.prototype.toFixed`: the nearest fixed-point decimal, ties to the larger magnitude.
pub fn to_fixed(x: f64, digits: usize) -> String {
    if !x.is_finite() {
        return number_text(x);
    }
    let (sign, x) = if x < 0.0 { ("-", -x) } else { ("", x) };
    if x >= 1e21 {
        return format!("{sign}{}", number_text(x));
    }
    // An exact tie needs a dyadic expansion of exactly digits + 1 fractional places, ending in 5;
    // only then can the formatter's ties-to-even disagree with ties-away.
    let text = if fractional_binary_digits(x) == digits + 1 {
        let exact = format!("{x:.prec$}", prec = digits + 1);
        increment_decimal(&exact[..exact.len() - 1])
    } else {
        format!("{x:.digits$}")
    };
    let text = text.strip_suffix('.').unwrap_or(&text).to_string();
    format!("{sign}{text}")
}

/// `Number.prototype.toPrecision`: `digits` significant digits, ties to the larger magnitude.
pub fn to_precision(x: f64, digits: usize) -> String {
    if !x.is_finite() {
        return number_text(x);
    }
    let digits = digits.max(1);
    let (sign, x) = if x < 0.0 { ("-", -x) } else { ("", x) };
    let (mantissa, exponent) = if x == 0.0 {
        ("0".repeat(digits), 0_i32)
    } else {
        let (exact, mut exponent) = exact_significant_digits(x);
        let mut kept: Vec<u8> = exact.bytes().take(digits).collect();
        kept.resize(digits, b'0');
        if exact.as_bytes().get(digits).is_some_and(|d| *d >= b'5') && increment_digits(&mut kept) {
            kept.insert(0, b'1');
            kept.truncate(digits);
            exponent += 1;
        }
        (String::from_utf8(kept).expect("ascii digits"), exponent)
    };
    let p = digits as i32;
    if exponent < -6 || exponent >= p {
        let body = if digits == 1 {
            mantissa.clone()
        } else {
            format!("{}.{}", &mantissa[..1], &mantissa[1..])
        };
        let mark = if exponent > 0 { '+' } else { '-' };
        return format!("{sign}{body}e{mark}{}", exponent.abs());
    }
    if exponent == p - 1 {
        return format!("{sign}{mantissa}");
    }
    if exponent >= 0 {
        let split = (exponent + 1) as usize;
        return format!("{sign}{}.{}", &mantissa[..split], &mantissa[split..]);
    }
    format!(
        "{sign}0.{}{mantissa}",
        "0".repeat((-(exponent + 1)) as usize)
    )
}

/// `String(x)`: the shortest decimal that reads back as `x`, in ECMAScript's layout.
pub fn number_text(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.is_infinite() {
        return if x > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        };
    }
    if x == 0.0 {
        return "0".into();
    }
    ryu_js::Buffer::new().format_finite(x).to_string()
}

/// `Number(text)` for the decimal forms the policy formats; anything else is NaN.
pub fn parse_number(text: &str) -> f64 {
    let text = text.trim();
    match text {
        "" => return 0.0,
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    let decimal = text
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'+' | b'-' | b'e' | b'E'))
        && text.bytes().any(|b| b.is_ascii_digit());
    if !decimal {
        return f64::NAN;
    }
    text.parse::<f64>().unwrap_or(f64::NAN)
}

/// How many fractional binary (so decimal) places the exact value of a finite `x` has.
fn fractional_binary_digits(x: f64) -> usize {
    if x == 0.0 || x.fract() == 0.0 {
        return 0;
    }
    let bits = x.to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i64;
    let fraction = bits & ((1 << 52) - 1);
    let mantissa = if exponent == 0 {
        fraction
    } else {
        fraction | (1 << 52)
    };
    let shift = 1075 - exponent.max(1) - mantissa.trailing_zeros() as i64;
    shift.max(0) as usize
}

/// The exact decimal expansion of a positive finite `x`: its significant digits (no leading
/// zeros, trailing zeros trimmed) and the decimal exponent of the first one.
fn exact_significant_digits(x: f64) -> (String, i32) {
    let text = format!("{x:.800e}");
    let (mantissa, exponent) = text.split_once('e').expect("exponent form");
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let digits = digits.trim_end_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    (digits.to_string(), exponent.parse().expect("exponent"))
}

/// Adds one unit in the last place to an ASCII digit run; true when it carried out of the front.
fn increment_digits(digits: &mut [u8]) -> bool {
    for digit in digits.iter_mut().rev() {
        if *digit == b'9' {
            *digit = b'0';
        } else {
            *digit += 1;
            return false;
        }
    }
    true
}

/// `text` is a non-negative fixed-point decimal; returns it plus one unit in its last place.
fn increment_decimal(text: &str) -> String {
    let mut bytes = text.as_bytes().to_vec();
    let mut carry = true;
    for byte in bytes.iter_mut().rev() {
        if *byte == b'.' {
            continue;
        }
        if *byte == b'9' {
            *byte = b'0';
        } else {
            *byte += 1;
            carry = false;
            break;
        }
    }
    if carry {
        bytes.insert(0, b'1');
    }
    String::from_utf8(bytes).expect("ascii digits")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn math_max_min_follow_nan_and_signed_zero() {
        assert!(max(1.0, f64::NAN).is_nan());
        assert!(min(f64::NAN, 1.0).is_nan());
        assert!(max(-0.0, 0.0).is_sign_positive());
        assert!(min(0.0, -0.0).is_sign_negative());
        assert_eq!(max_of([]), f64::NEG_INFINITY);
        assert_eq!(min_of([]), f64::INFINITY);
    }

    #[test]
    fn math_round_rounds_halves_up() {
        assert_eq!(round(2.5), 3.0);
        assert_eq!(round(-2.5), -2.0);
        assert!(round(-0.4).is_sign_negative());
        assert_eq!(round(0.49999999999999994), 0.0);
        assert_eq!(round(4503599627370495.5), 4503599627370496.0);
    }

    #[test]
    fn to_fixed_breaks_exact_ties_away_from_zero() {
        assert_eq!(to_fixed(1.0 / 2048.0, 10), "0.0004882813");
        assert_eq!(to_fixed(0.5, 0), "1");
        assert_eq!(to_fixed(2.5, 0), "3");
        assert_eq!(to_fixed(1.005, 2), "1.00");
        assert_eq!(to_fixed(-1e-12, 10), "-0.0000000000");
        assert_eq!(to_fixed(1e21, 2), "1e+21");
        assert!(handle_rounding_error(-1e-12).is_sign_negative());
    }

    #[test]
    fn to_precision_matches_the_spec_layouts() {
        assert_eq!(to_precision(0.1 + 0.2, 12), "0.300000000000");
        assert_eq!(to_precision(1234567890125.0, 12), "1.23456789013e+12");
        assert_eq!(to_precision(0.0000001234, 3), "1.23e-7");
        assert_eq!(to_precision(123.456, 3), "123");
        assert_eq!(to_precision(0.000123, 2), "0.00012");
        assert_eq!(to_precision(0.0, 3), "0.00");
        assert_eq!(to_precision(9.999, 2), "10");
    }

    #[test]
    fn number_text_is_the_shortest_round_trip() {
        assert_eq!(number_text(0.1 + 0.2), "0.30000000000000004");
        assert_eq!(number_text(-0.0), "0");
        assert_eq!(number_text(1e21), "1e+21");
        assert_eq!(number_text(1.5e-7), "1.5e-7");
        assert_eq!(number_text(100.0), "100");
        assert_eq!(parse_number("1.23456789013e+12"), 1234567890130.0);
        assert!(parse_number("inf").is_nan());
    }
}
