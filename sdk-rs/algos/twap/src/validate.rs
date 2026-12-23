//! Bounds on client-supplied TWAP options and restored state. The TS worker
//! trusted them; a server shared by every account cannot.

use crate::TwapMarketView;
use crate::types::{TwapOptions, TwapState, TwapStatus};

/// The web form's and frame API's slice cap (`TWAP_MAX_ORDERS`).
pub const MAX_ORDERS_COUNT: u32 = 1_000;

/// Running TWAPs one account may hold; the chaser book caps chases at 50.
pub const MAX_TWAPS_PER_ACCOUNT: usize = 20;

/// How long past its next slice a restored running TWAP may still resume.
pub const SCHEDULE_GRACE_MS: f64 = 60_000.0;

/// Finished TWAP ids an account remembers so a stale client cannot revive them.
pub const RETIRED_IDS_KEPT: usize = 1_024;

pub fn options(options: &TwapOptions) -> Result<(), String> {
    if !(options.size.is_finite() && options.size > 0.0) {
        return Err("size must be a positive number".to_owned());
    }
    if !(options.duration.is_finite() && options.duration > 0.0) {
        return Err("duration must be a positive number of minutes".to_owned());
    }
    if !(1..=MAX_ORDERS_COUNT).contains(&options.orders_count) {
        return Err(format!(
            "ordersCount must be between 1 and {MAX_ORDERS_COUNT}"
        ));
    }
    if !(0.0..=100.0).contains(&options.randomness_percentage) {
        return Err("randomnessPercentage must be between 0 and 100".to_owned());
    }
    if options
        .timeout_pct
        .is_some_and(|pct| !(0.0..=100.0).contains(&pct))
    {
        return Err("timeoutPct must be between 0 and 100".to_owned());
    }
    if !(options.chaser_delay.is_finite() && options.chaser_delay >= 0.0) {
        return Err("chaserDelay must be a non-negative number".to_owned());
    }
    Ok(())
}

/// A new plan with a slice below the market minimum (the larger of the amount
/// step and the venue's order minimum) would refuse every such slice (AGT-286). The
/// smallest slice is the worst randomness can draw, floored to the step as
/// `whole_steps` sends it; the web preflight checks the same amount.
/// The reason is static in wasm because every venue carries it and the web preflight has
/// the numbers; a hosted server's reason is all a DELEGATED client sees, so it names them.
pub fn slice_minimum(options: &TwapOptions, view: &dyn TwapMarketView) -> Result<(), String> {
    let Some((step, minimum)) = view
        .amount_rules(
            options.symbol(),
            options.slice_kind(),
            options.reduce_only,
            options.orders_count,
        )
        .map(|(step, min)| (step, step.max(min)))
        .filter(|(_, minimum)| minimum.is_finite() && *minimum > 0.0)
    else {
        return Ok(());
    };
    let mut smallest = options.size / f64::from(options.orders_count);
    if options.orders_count > 1 {
        smallest *= 1.0 - options.randomness_percentage / 100.0;
    }
    // A NaN step fails this test; an infinite one already failed the filter.
    if step > 0.0 {
        smallest = (smallest / step + 1e-9).floor() * step;
    }
    if smallest / minimum + 1e-9 < 1.0 {
        #[cfg(not(target_arch = "wasm32"))]
        return Err(crate::refusal::slice_minimum(
            options,
            step,
            minimum,
            view.refusal_market(options.symbol(), options.slice_kind()),
        ));
        #[cfg(target_arch = "wasm32")]
        return Err(
            "a slice is below the market minimum; use fewer slices or a larger size".to_owned(),
        );
    }
    Ok(())
}

/// A restore is a claim from one client's storage, which can be stale or come
/// from another tab: refuse anything finished, inflated or no longer driven.
pub fn restored(options: &TwapOptions, state: &TwapState, now_ms: f64) -> Result<(), String> {
    self::options(options)?;
    // Clients file the echoed state under its accountName.
    if state.account_name != options.account_name {
        return Err("restored state names another account than its options".to_owned());
    }
    if state.orders_count != options.orders_count
        || state.orders_sizes.len() > options.orders_count as usize
    {
        return Err("restored slices exceed ordersCount".to_owned());
    }
    if state
        .orders_sizes
        .iter()
        .any(|size| !(size.is_finite() && *size >= 0.0))
    {
        return Err("restored slice sizes must be finite and non-negative".to_owned());
    }
    if !state.next_order_at.is_finite() {
        return Err("restored nextOrderAt must be finite".to_owned());
    }
    match state.status {
        TwapStatus::Completed => return Err("it already completed".to_owned()),
        TwapStatus::Idle => return Err("it never started".to_owned()),
        TwapStatus::Running | TwapStatus::Paused => {}
    }
    let in_flight = state.in_flight.as_ref();
    // A last slice still being placed is settled on restore, not refused, and resting
    // limit slices in their last interval are the TWAP's to cancel when it ends.
    if state.orders_sizes.is_empty() && in_flight.is_none() && state.limit_slices.is_empty() {
        return Err("no slices remain".to_owned());
    }
    if in_flight.is_some_and(|slice| !(slice.size.is_finite() && slice.size > 0.0)) {
        return Err("its in-flight slice is invalid".to_owned());
    }
    if state.orders_sizes.len() as u64
        + u64::from(state.orders_executed)
        + u64::from(in_flight.is_some())
        > u64::from(options.orders_count)
    {
        return Err("remaining and executed slices exceed ordersCount".to_owned());
    }
    let remaining: f64 =
        state.orders_sizes.iter().sum::<f64>() + in_flight.map_or(0.0, |slice| slice.size);
    if remaining > options.size * (1.0 + 1e-9) {
        return Err("remaining slices exceed the TWAP size".to_owned());
    }
    // A paused TWAP places nothing until the user resumes it.
    if state.status == TwapStatus::Running {
        let interval_ms = options.duration / f64::from(options.orders_count) * 60_000.0;
        let latest_ms = state.next_order_at
            + interval_ms * (1.0 + options.randomness_percentage / 100.0)
            + SCHEDULE_GRACE_MS;
        if now_ms > latest_ms {
            return Err(if in_flight.is_some() {
                "its saved schedule expired with a slice still pending; check your open orders and fills before restarting it"
            } else {
                "its saved schedule has expired"
            }
            .to_owned());
        }
    }
    Ok(())
}
