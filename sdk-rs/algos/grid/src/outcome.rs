//! What the grid does with each order answer. Unknown is never resent, and an answer that
//! does not prove an order is gone never counts as proof.

/// Reads of an order whose outcome is unknown, each after this delay: the chaser's
/// schedule for a lost placement.
pub const SETTLE_CHECKS_MS: [u64; 4] = [1_000, 2_000, 4_000, 8_000];
/// Definite refusals in a row before the grid pauses, as a TWAP does.
pub const REFUSALS_BEFORE_PAUSE: u32 = 5;
/// Retries of a close or stop that was proven not to exist, as nuke does for a close.
pub const CLOSE_RETRIES: u32 = 3;

/// Why a grid paused or stopped: one closed list for the state frame, activity, audit and
/// push.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    User,
    MaxLoss,
    Duration,
    UnknownOutcome,
    VenueRejected,
    /// Refused before it reached the venue, and a retry cannot help.
    NotSent,
    RefusedRepeatedly,
    BelowMinimum,
    PositionMismatch,
    StopUnconfirmed,
    ServerRestart,
    OwnerMoved,
    NoClient48h,
    ProxyTokenExpired,
}

impl StopReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::MaxLoss => "maxLoss",
            Self::Duration => "duration",
            Self::UnknownOutcome => "unknownOutcome",
            Self::VenueRejected => "venueRejected",
            Self::NotSent => "notSent",
            Self::RefusedRepeatedly => "refusedRepeatedly",
            Self::BelowMinimum => "belowMinimum",
            Self::PositionMismatch => "positionMismatch",
            Self::StopUnconfirmed => "stopUnconfirmed",
            Self::ServerRestart => "serverRestart",
            Self::OwnerMoved => "ownerMoved",
            Self::NoClient48h => "noClient48h",
            Self::ProxyTokenExpired => "proxyTokenExpired",
        }
    }
}

/// A placement that did not succeed. A failure that does not say what happened is
/// `Unknown`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    Unknown,
    NotSent {
        retryable: bool,
    },
    /// Post-only, and it would have traded at once.
    PostOnlyCross,
    Rejected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LevelAction {
    RetryAfter {
        ms: u64,
    },
    /// Place it again once [`crate::GridPlan::may_rest`] allows it.
    WaitForMarket,
    Pause(StopReason),
    /// Cancel the other levels and keep the position and its stops. After an unknown
    /// outcome the order still counts towards the ceiling and is looked up, never resent.
    Stop(StopReason),
}

/// `refusals` counts the definite refusals in a row, this one included.
pub fn level_placement(placement: Placement, refusals: u32) -> LevelAction {
    match placement {
        Placement::Unknown => LevelAction::Stop(StopReason::UnknownOutcome),
        Placement::NotSent { retryable: true } if refusals < REFUSALS_BEFORE_PAUSE => {
            LevelAction::RetryAfter {
                ms: 1_000 << refusals.saturating_sub(1),
            }
        }
        Placement::NotSent { retryable: true } => LevelAction::Pause(StopReason::RefusedRepeatedly),
        Placement::NotSent { retryable: false } => LevelAction::Pause(StopReason::NotSent),
        Placement::PostOnlyCross => LevelAction::WaitForMarket,
        Placement::Rejected => LevelAction::Stop(StopReason::VenueRejected),
    }
}

/// The delay before the next read of an unknown order, or `None` once the schedule is
/// spent. It then stays blocked, counted as live, until the user resumes.
pub fn next_settle_check(checks_done: usize) -> Option<u64> {
    SETTLE_CHECKS_MS.get(checks_done).copied()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelOutcome {
    Confirmed,
    /// The venue says the order already ended.
    AlreadyEnded,
    /// Unknown, or no answer within 8 seconds.
    Unconfirmed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelAction {
    Ended,
    /// It may have filled: read the order and book any fill.
    ReadOrder,
    /// Treat the level as live and do not replace it.
    Pause(StopReason),
    /// Treat the level as live, stay `stopping` and close whatever fills.
    KeepWatching,
}

pub fn level_cancel(outcome: CancelOutcome, closing_for_loss: bool) -> CancelAction {
    match outcome {
        CancelOutcome::Confirmed => CancelAction::Ended,
        CancelOutcome::AlreadyEnded => CancelAction::ReadOrder,
        CancelOutcome::Unconfirmed if closing_for_loss => CancelAction::KeepWatching,
        CancelOutcome::Unconfirmed => CancelAction::Pause(StopReason::UnknownOutcome),
    }
}

/// What an accepted level needs when its own stop is not there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachedStop {
    LookUpAfter {
        ms: u64,
    },
    CancelLevel,
    /// Place a separate stop for the filled part and cancel the level. Neither waits for
    /// the other, because the remainder has no stop to lose.
    CancelLevelAndPlaceStop,
}

/// The venue accepted the level and refused its stop.
pub fn attached_stop_refused(filled: f64) -> AttachedStop {
    // Anything but a proven zero fill counts as filled.
    if filled == 0.0 {
        AttachedStop::CancelLevel
    } else {
        AttachedStop::CancelLevelAndPlaceStop
    }
}

/// The level is accepted and nothing confirms its stop yet. The stop is never resent.
pub fn attached_stop_unconfirmed(checks_done: usize, filled: f64) -> AttachedStop {
    next_settle_check(checks_done).map_or_else(
        || attached_stop_refused(filled),
        |ms| AttachedStop::LookUpAfter { ms },
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LevelState {
    Resting,
    /// Confirmed filled or cancelled.
    Ended,
    Unknown,
}

/// What a stop that is confirmed gone means. Asked only for a stop the grid did not
/// cancel itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MissingStop {
    /// The venue removed it because nothing was left to protect: its normal cancel.
    ConfirmedCancel,
    /// Bot inventory has no stop: place a separate one at once.
    PlaceStop,
    /// The level may still fill with no stop: cancel it and show it as unprotected. A
    /// separate stop does not replace the cancel: the venue removes one when the position
    /// goes flat.
    CancelUnprotectedLevel,
    /// Both: place a separate stop for the inventory, then cancel the level.
    PlaceStopThenCancelLevel,
}

/// A removed stop is a normal cancel only once its level no longer rests (lead,
/// 2026-12-22). A flat position does not prove that: a partly filled level's filled part
/// can close while the remainder rests. An unknown level counts as resting.
pub fn stop_gone(level: LevelState, inventory: f64) -> MissingStop {
    match (level, inventory == 0.0) {
        (LevelState::Ended, true) => MissingStop::ConfirmedCancel,
        (LevelState::Ended, false) => MissingStop::PlaceStop,
        (_, true) => MissingStop::CancelUnprotectedLevel,
        (_, false) => MissingStop::PlaceStopThenCancelLevel,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopAction {
    Retry,
    /// Keep any old stop, cancel the opening levels, place none and pause with
    /// `stopUnconfirmed`. `look_up` when the stop may exist, `warn` when the fill has no
    /// other stop and the user must be told the position may be unprotected.
    PauseUnconfirmed {
        look_up: bool,
        warn: bool,
    },
    /// The stop is proven refused and nothing else protects the filled part: close that
    /// part at market, reduce-only, then pause with `stopUnconfirmed` and tell the user
    /// (lead, 2026-12-28). A stop is often refused because price is already past it, so
    /// waiting only grows the loss. [`market_close`] answers a close that fails.
    CloseThenPause,
}

/// A separate stop that was not placed. `retries` counts those already made. An unknown
/// outcome is looked up, never resent, and never leads to a close.
pub fn separate_stop(placement: Placement, retries: u32, other_stop: bool) -> StopAction {
    match placement {
        Placement::Unknown => StopAction::PauseUnconfirmed {
            look_up: true,
            warn: !other_stop,
        },
        _ if retries < CLOSE_RETRIES => StopAction::Retry,
        _ if other_stop => StopAction::PauseUnconfirmed {
            look_up: false,
            warn: false,
        },
        _ => StopAction::CloseThenPause,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseAction {
    Retry,
    /// Resting closing orders already use the position: cancel them, then retry.
    CancelClosingLevelsThenRetry,
    /// Send no further close. The venue stops stay and the user is told to check the
    /// position.
    KeepStopsAndTellUser,
}

/// A market close at the loss limit that did not go through. `retries` counts those
/// already made.
pub fn market_close(placement: Placement, retries: u32, closing_orders_rest: bool) -> CloseAction {
    match placement {
        Placement::Unknown => CloseAction::KeepStopsAndTellUser,
        _ if retries >= CLOSE_RETRIES => CloseAction::KeepStopsAndTellUser,
        Placement::Rejected if closing_orders_rest => CloseAction::CancelClosingLevelsThenRetry,
        _ => CloseAction::Retry,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_order_is_never_resent() {
        for count in 0..10 {
            assert_eq!(
                level_placement(Placement::Unknown, count),
                LevelAction::Stop(StopReason::UnknownOutcome)
            );
            assert_eq!(
                market_close(Placement::Unknown, count, true),
                CloseAction::KeepStopsAndTellUser
            );
            assert_eq!(
                separate_stop(Placement::Unknown, count, true),
                StopAction::PauseUnconfirmed {
                    look_up: true,
                    warn: false
                }
            );
        }
    }

    #[test]
    fn refused_levels_back_off_then_pause() {
        let refused = Placement::NotSent { retryable: true };
        let delays: Vec<_> = (1..=5).map(|n| level_placement(refused, n)).collect();
        assert_eq!(
            delays,
            [
                LevelAction::RetryAfter { ms: 1_000 },
                LevelAction::RetryAfter { ms: 2_000 },
                LevelAction::RetryAfter { ms: 4_000 },
                LevelAction::RetryAfter { ms: 8_000 },
                LevelAction::Pause(StopReason::RefusedRepeatedly),
            ]
        );
        assert_eq!(
            level_placement(Placement::NotSent { retryable: false }, 1),
            LevelAction::Pause(StopReason::NotSent)
        );
        assert_eq!(
            level_placement(Placement::PostOnlyCross, 9),
            LevelAction::WaitForMarket
        );
        assert_eq!(
            level_placement(Placement::Rejected, 1),
            LevelAction::Stop(StopReason::VenueRejected)
        );
    }

    #[test]
    fn a_removed_stop_is_a_cancel_only_once_its_level_has_ended() {
        use LevelState::{Ended, Resting, Unknown};
        assert_eq!(stop_gone(Ended, 0.0), MissingStop::ConfirmedCancel);
        assert_eq!(stop_gone(Ended, 0.5), MissingStop::PlaceStop);
        for level in [Resting, Unknown] {
            assert_eq!(stop_gone(level, 0.0), MissingStop::CancelUnprotectedLevel);
            assert_eq!(stop_gone(level, 0.5), MissingStop::PlaceStopThenCancelLevel);
            assert_eq!(
                stop_gone(level, f64::NAN),
                MissingStop::PlaceStopThenCancelLevel
            );
        }
        assert_eq!(stop_gone(Ended, f64::NAN), MissingStop::PlaceStop);
    }

    #[test]
    fn a_level_without_its_stop_is_looked_up_then_cancelled() {
        for (done, ms) in SETTLE_CHECKS_MS.into_iter().enumerate() {
            assert_eq!(
                attached_stop_unconfirmed(done, 0.0),
                AttachedStop::LookUpAfter { ms }
            );
        }
        assert_eq!(attached_stop_unconfirmed(4, 0.0), AttachedStop::CancelLevel);
        assert_eq!(
            attached_stop_unconfirmed(4, 0.1),
            AttachedStop::CancelLevelAndPlaceStop
        );
        assert_eq!(attached_stop_refused(0.0), AttachedStop::CancelLevel);
        assert_eq!(
            attached_stop_refused(f64::NAN),
            AttachedStop::CancelLevelAndPlaceStop
        );
    }

    #[test]
    fn a_cancel_that_is_not_proven_keeps_the_level_live() {
        assert_eq!(
            level_cancel(CancelOutcome::Unconfirmed, false),
            CancelAction::Pause(StopReason::UnknownOutcome)
        );
        assert_eq!(
            level_cancel(CancelOutcome::Unconfirmed, true),
            CancelAction::KeepWatching
        );
        assert_eq!(
            level_cancel(CancelOutcome::AlreadyEnded, true),
            CancelAction::ReadOrder
        );
        assert_eq!(
            level_cancel(CancelOutcome::Confirmed, false),
            CancelAction::Ended
        );
    }

    #[test]
    fn only_a_proven_refusal_with_no_other_stop_closes_the_fill() {
        for refused in [Placement::Rejected, Placement::NotSent { retryable: true }] {
            assert_eq!(separate_stop(refused, 2, false), StopAction::Retry);
            assert_eq!(separate_stop(refused, 3, false), StopAction::CloseThenPause);
            assert_eq!(
                separate_stop(refused, 3, true),
                StopAction::PauseUnconfirmed {
                    look_up: false,
                    warn: false
                }
            );
        }
        assert_eq!(
            separate_stop(Placement::Unknown, 3, false),
            StopAction::PauseUnconfirmed {
                look_up: true,
                warn: true
            }
        );
    }

    #[test]
    fn proven_failures_of_protection_retry_three_times() {
        let refused = Placement::NotSent { retryable: false };
        for retries in 0..3 {
            assert_eq!(separate_stop(refused, retries, false), StopAction::Retry);
            assert_eq!(market_close(refused, retries, true), CloseAction::Retry);
            assert_eq!(
                market_close(Placement::Rejected, retries, true),
                CloseAction::CancelClosingLevelsThenRetry
            );
        }
        assert_eq!(
            market_close(Placement::Rejected, 3, true),
            CloseAction::KeepStopsAndTellUser
        );
    }
}
