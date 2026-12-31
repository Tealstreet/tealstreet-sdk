//! The dynamic grid strategy (Strategy Bots Phase 1).
//!
//! Planning and the order outcome rules are pure functions. `factory` runs them on the
//! shared algo runtime and is the only part that reaches an account. See the README for
//! the rules they follow.

mod answer;
mod book;
pub mod factory;
mod ledger;
mod outcome;
mod pack;
mod plan;
mod reanchor;
mod rounding;

pub use outcome::{
    AfterCancel, AttachedStop, CLOSE_RETRIES, CancelAction, CancelOutcome, CloseAction,
    LevelAction, LevelState, MissingStop, Placement, REFUSALS_BEFORE_PAUSE, SETTLE_CHECKS_MS,
    StopAction, StopReason, attached_stop_absent, attached_stop_unconfirmed, level_cancel,
    level_placement, market_close, next_settle_check, protect_after_cancel, separate_stop,
    stop_gone, uncovered,
};
pub use pack::{TooLarge, UNPACKED_MAX, pack, unpack};
pub use plan::{
    Fees, GridLevel, GridParams, GridPlan, GridSide, LIQUIDATION_GAP, MAX_GRID_LEVELS,
    MIN_GRID_LEVELS, Margin, MarketRules, ORDERS_PER_LEVEL, PlanContext, Quote, SHARED_STOPS,
    Spacing, StartRefusal, Terms, plan,
};
pub use reanchor::{REANCHOR_INTERVAL_MS, Reanchor, ReanchorInput, StayReason, reanchor};
