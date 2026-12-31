/// ECMAScript Math.min on two Number operands: propagate NaN and prefer -0.
pub fn math_min(left: f64, right: f64) -> f64 {
    if left.is_nan() || right.is_nan() {
        f64::NAN
    } else if left == 0.0 && right == 0.0 {
        if left.is_sign_negative() || right.is_sign_negative() {
            -0.0
        } else {
            0.0
        }
    } else {
        left.min(right)
    }
}

/// ECMAScript Math.max on two Number operands: propagate NaN and prefer +0.
pub fn math_max(left: f64, right: f64) -> f64 {
    if left.is_nan() || right.is_nan() {
        f64::NAN
    } else if left == 0.0 && right == 0.0 {
        if left.is_sign_positive() || right.is_sign_positive() {
            0.0
        } else {
            -0.0
        }
    } else {
        left.max(right)
    }
}

/// ECMAScript Math.max(...values): -Infinity when empty, NaN if any operand is.
pub fn math_max_of(values: impl IntoIterator<Item = f64>) -> f64 {
    values.into_iter().fold(f64::NEG_INFINITY, math_max)
}

/// ECMAScript Math.min(...values): Infinity when empty, NaN if any operand is.
pub fn math_min_of(values: impl IntoIterator<Item = f64>) -> f64 {
    values.into_iter().fold(f64::INFINITY, math_min)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spread_extrema_follow_nan_and_signed_zero() {
        assert_eq!(math_max_of([]), f64::NEG_INFINITY);
        assert_eq!(math_min_of([]), f64::INFINITY);
        assert!(math_max_of([1.0, f64::NAN, 2.0]).is_nan());
        assert!(math_min_of([f64::NAN, 1.0]).is_nan());
        assert!(math_max_of([-0.0, 0.0]).is_sign_positive());
        assert!(math_min_of([0.0, -0.0]).is_sign_negative());
        assert!(math_max_of([-0.0]).is_sign_negative());
        assert_eq!(math_max_of([3.0, -1.0, 2.0]), 3.0);
        assert_eq!(math_min_of([3.0, -1.0, 2.0]), -1.0);
    }
}
