//! Moving a flat grid's range in its favour, by whole spacings.

use crate::plan::{
    GridParams, GridPlan, GridSide, PlanContext, Spacing, StartRefusal, build, positive, raw_price,
};
use crate::rounding::{Round, steps};

pub const REANCHOR_INTERVAL_MS: f64 = 60_000.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReanchorInput {
    pub price: f64,
    /// Bot inventory is zero and certain.
    pub flat: bool,
    pub unanswered_command: bool,
    /// `None` before the first re-anchor.
    pub since_last_ms: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StayReason {
    HoldingInventory,
    UnansweredCommand,
    TooSoon,
    PriceInRange,
    /// The new range fails a start check. The old range is still valid, so it stays.
    Refused(StartRefusal),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Reanchor {
    Stay(StayReason),
    /// Every old level is cancelled and confirmed before the first of these is placed.
    Move(GridPlan),
    /// The capped level size fell below the venue minimum: pause with `belowMinimum`.
    PauseBelowMinimum,
}

/// `start` is the plan the grid was admitted with: its size and notional are the caps, so
/// repeated moves cannot add up to more. `current` is the range now in use.
pub fn reanchor(
    params: &GridParams,
    context: &PlanContext,
    start: &GridPlan,
    current: &GridPlan,
    input: ReanchorInput,
) -> Reanchor {
    if !input.flat {
        return Reanchor::Stay(StayReason::HoldingInventory);
    }
    if input.unanswered_command {
        return Reanchor::Stay(StayReason::UnansweredCommand);
    }
    // A clock that went backwards, or is not a number, is not proof that a minute passed.
    if input
        .since_last_ms
        .is_some_and(|ms| ms.is_nan() || ms < REANCHOR_INTERVAL_MS)
    {
        return Reanchor::Stay(StayReason::TooSoon);
    }
    let shift = spacings_beyond(params, input.price);
    if shift <= f64::from(current.shift) || shift > f64::from(u32::MAX) {
        return Reanchor::Stay(StayReason::PriceInRange);
    }

    match moved(params, context, start, shift as u32) {
        Ok(plan) => Reanchor::Move(plan),
        Err(StartRefusal::BelowMinimum { .. }) => Reanchor::PauseBelowMinimum,
        Err(refusal) => Reanchor::Stay(StayReason::Refused(refusal)),
    }
}

/// The range `shift` spacings from the start, within the size and notional of `start`.
pub(crate) fn moved(
    params: &GridParams,
    context: &PlanContext,
    start: &GridPlan,
    shift: u32,
) -> Result<GridPlan, StartRefusal> {
    let market = context.market;
    let start_lots =
        steps(start.level_size, market.amount_step, Round::Nearest) * start.levels.len() as f64;
    let capped_lots = |price_sum: f64| {
        // Equal levels: the notional is one level's size times the sum of their prices.
        let level = start.notional / (price_sum * market.contract_size);
        let lots = steps(level, market.amount_step, Round::Down) * f64::from(params.levels);
        lots.min(start_lots)
    };
    build(params, context, shift, capped_lots)
}

/// Whole spacings `price` sits beyond the start range, in the grid's favour.
fn spacings_beyond(params: &GridParams, price: f64) -> f64 {
    if !positive(price) {
        return 0.0;
    }
    let edge = match params.side {
        GridSide::Long => params.upper,
        GridSide::Short => params.lower,
    };
    let beyond = match params.spacing {
        Spacing::Arithmetic => (price - edge) / (raw_price(params, 1.0) - params.lower),
        Spacing::Geometric => (price / edge).ln() / (raw_price(params, 1.0) / params.lower).ln(),
    };
    let beyond = match params.side {
        GridSide::Long => beyond,
        GridSide::Short => -beyond,
    };
    steps(beyond, 1.0, Round::Down).max(0.0)
}
