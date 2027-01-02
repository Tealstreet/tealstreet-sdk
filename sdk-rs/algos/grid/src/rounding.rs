//! Rounding to a venue step. A value within float noise of a step counts as on it, so
//! `0.3 / 0.1` never loses a lot.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Round {
    Down,
    Nearest,
    Up,
}

/// How many whole steps `value` holds.
pub(crate) fn steps(value: f64, step: f64, round: Round) -> f64 {
    let exact = value / step;
    let nearest = exact.round();
    if (exact - nearest).abs() <= 1e-12 * exact.abs().max(1.0) {
        return nearest;
    }
    match round {
        Round::Down => exact.floor(),
        Round::Nearest => nearest,
        Round::Up => exact.ceil(),
    }
}

/// `count` steps, trimmed to the step's own decimals.
pub(crate) fn from_steps(count: f64, step: f64) -> f64 {
    let text = step.to_string();
    let decimals = text.find('.').map_or(0, |dot| text.len() - dot - 1);
    format!("{:.decimals$}", count * step)
        .parse()
        .unwrap_or(count * step)
}

pub(crate) fn to_step(value: f64, step: f64, round: Round) -> f64 {
    from_steps(steps(value, step, round), step)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_noise_does_not_lose_or_add_a_step() {
        assert_eq!(steps(0.3, 0.1, Round::Down), 3.0);
        assert_eq!(steps(0.1 + 0.2, 0.1, Round::Up), 3.0);
        assert_eq!(to_step(1.005, 0.01, Round::Down), 1.0);
        assert_eq!(to_step(1.005, 0.01, Round::Up), 1.01);
        assert_eq!(to_step(0.000_012_34, 0.000_001, Round::Nearest), 0.000_012);
        assert_eq!(to_step(12_349.0, 10.0, Round::Down), 12_340.0);
    }
}
