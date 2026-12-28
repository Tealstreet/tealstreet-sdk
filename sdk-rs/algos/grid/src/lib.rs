//! Planning for the dynamic grid strategy (Strategy Bots Phase 1).
//!
//! Everything here is a pure function of its inputs. The crate owns no clock, timer,
//! socket or engine handle, and it sends no orders: the runtime that acts on these
//! answers is a later build step. See the README for the rules it follows.

mod outcome;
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
pub use plan::{
    Fees, GridLevel, GridParams, GridPlan, GridSide, LIQUIDATION_GAP, MAX_GRID_LEVELS,
    MIN_GRID_LEVELS, Margin, MarketRules, ORDERS_PER_LEVEL, PlanContext, Quote, Spacing,
    StartRefusal, plan,
};
pub use reanchor::{REANCHOR_INTERVAL_MS, Reanchor, ReanchorInput, StayReason, reanchor};
