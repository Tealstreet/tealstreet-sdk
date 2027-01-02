//! What the grid does with each order answer. Unknown is never resent, and an answer that
//! does not prove an order is gone never counts as proof.

use serde::{Deserialize, Serialize};

use crate::rounding::{Round, from_steps, steps};

/// Reads of an order whose outcome is unknown, each after this delay: the chaser's
/// schedule for a lost placement.
pub const SETTLE_CHECKS_MS: [u64; 4] = [1_000, 2_000, 4_000, 8_000];
/// Definite refusals in a row before the grid pauses, as a TWAP does.
pub const REFUSALS_BEFORE_PAUSE: u32 = 5;
/// Retries of a close, as nuke does, and of a stop that a retry could still place.
pub const CLOSE_RETRIES: u32 = 3;

/// Why a grid paused or stopped: one closed list for the state frame, activity, audit and
/// push.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
    /// The saved copy a restore got can't be trusted, or the account no longer allows the grid.
    RestoreRefused,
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
            Self::RestoreRefused => "restoreRefused",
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
    /// The exchange refused it because it came after its expiry. That says nothing about the order, and
    /// can be sent again like any `NotSent` that is retryable.
    Expired,
    /// It waited too long behind other writes and never left. Nobody refused it, and it can be sent
    /// again like any `NotSent` that is retryable.
    NeverLeft,
    /// Post-only, and it would have traded at once.
    PostOnlyCross,
    /// The venue judged the order and refused it. A refusal that says nothing about the
    /// order, such as a rate limit, is `NotSent` and retryable.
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
        Placement::NotSent { retryable: true } | Placement::Expired | Placement::NeverLeft
            if refusals < REFUSALS_BEFORE_PAUSE =>
        {
            LevelAction::RetryAfter {
                ms: 1_000 << refusals.saturating_sub(1),
            }
        }
        Placement::NotSent { retryable: true } | Placement::Expired | Placement::NeverLeft => {
            LevelAction::Pause(StopReason::RefusedRepeatedly)
        }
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
    /// It never left, so the order is as it was.
    NotSent,
    /// The venue says the order is no longer open, but not whether it filled.
    EndedUnread,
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
    /// Treat the level as live. It may fill with no stop, so pause with `stopUnconfirmed`
    /// and tell the user this level may be unprotected.
    PauseUnprotected,
    /// Treat the level as live, stay `stopping` and close whatever fills.
    KeepWatching,
}

/// `has_stop` is false for a level whose own stop is gone, refused or unanswered.
pub fn level_cancel(
    outcome: CancelOutcome,
    closing_for_loss: bool,
    has_stop: bool,
) -> CancelAction {
    match outcome {
        CancelOutcome::Confirmed => CancelAction::Ended,
        CancelOutcome::AlreadyEnded => CancelAction::ReadOrder,
        CancelOutcome::NotSent => CancelAction::KeepWatching,
        CancelOutcome::Unconfirmed | CancelOutcome::EndedUnread if closing_for_loss => {
            CancelAction::KeepWatching
        }
        CancelOutcome::Unconfirmed | CancelOutcome::EndedUnread if !has_stop => {
            CancelAction::PauseUnprotected
        }
        CancelOutcome::Unconfirmed | CancelOutcome::EndedUnread => {
            CancelAction::Pause(StopReason::UnknownOutcome)
        }
    }
}

/// How much of a level's fill has neither a stop nor a close, in whole lots, so float dust
/// is zero. Every amount the functions below take comes from here.
///
/// `covered` is everything already stopped or closed. **A close counts from the moment it is
/// sent until it is proven refused**, so the same fill is never closed twice. Rounding leans
/// towards uncovered. `None` when either amount is not known.
pub fn uncovered(filled: f64, covered: f64, amount_step: f64) -> Option<f64> {
    let known = |value: f64| value.is_finite() && value >= 0.0;
    if !(known(filled) && known(covered) && amount_step.is_finite() && amount_step > 0.0) {
        return None;
    }
    let lots = steps(filled, amount_step, Round::Up) - steps(covered, amount_step, Round::Down);
    Some(from_steps(lots.max(0.0), amount_step))
}

/// What an accepted level needs when its own stop is not there. Every cancel here goes
/// through [`level_cancel`] with no stop, then [`protect_after_cancel`] once it settles,
/// because the level can fill until then.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachedStop {
    LookUpAfter {
        ms: u64,
    },
    CancelLevel,
    /// Place a separate stop for the filled part and cancel the level. Neither waits for
    /// the other, because the remainder has no stop to lose.
    CancelLevelAndPlaceStop,
    /// The stop may still be live, so place no other. Cancel the level, keep the stop
    /// blocked for a later look-up and pause with `stopUnconfirmed`. `warn` when the level
    /// has filled and the position may be unprotected.
    CancelLevelAndPause {
        warn: bool,
    },
}

/// The venue accepted the level, and its stop is proven absent: refused, or read as gone.
pub fn attached_stop_absent(uncovered: Option<f64>) -> AttachedStop {
    if uncovered == Some(0.0) {
        AttachedStop::CancelLevel
    } else {
        AttachedStop::CancelLevelAndPlaceStop
    }
}

/// The level is accepted and no read has said whether its stop exists. Silence is not
/// proof that it is gone, so the stop is never replaced.
pub fn attached_stop_unconfirmed(checks_done: usize, filled: Option<f64>) -> AttachedStop {
    next_settle_check(checks_done).map_or(
        AttachedStop::CancelLevelAndPause {
            warn: filled != Some(0.0),
        },
        |ms| AttachedStop::LookUpAfter { ms },
    )
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AfterCancel {
    Covered,
    /// Place a separate stop for this much at once; [`separate_stop`] answers a failure.
    PlaceStop {
        size: f64,
    },
    /// Place no stop. Pause with `stopUnconfirmed` and tell the user the position may be
    /// unprotected.
    PauseAndWarn,
}

/// The cancel of an unprotected level has settled, so its fill is final. A fill that landed
/// after the cancel was decided shows up here. `protection_unanswered` when a stop **or a
/// close** of this level has no answer yet: another stop could then be refused and lead to a
/// second close of the same fill, so none is placed.
pub fn protect_after_cancel(uncovered: Option<f64>, protection_unanswered: bool) -> AfterCancel {
    match uncovered {
        Some(0.0) => AfterCancel::Covered,
        Some(size) if size > 0.0 && !protection_unanswered => AfterCancel::PlaceStop { size },
        _ => AfterCancel::PauseAndWarn,
    }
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

/// `inventory` is the level's [`uncovered`] fill. Either cancel goes through
/// [`level_cancel`] with no stop, then [`protect_after_cancel`] once it settles.
///
/// A removed stop is a normal cancel only once its level no longer rests (lead,
/// 2026-12-22). A flat position does not prove that: a partly filled level's filled part
/// can close while the remainder rests. An unknown level counts as resting.
pub fn stop_gone(level: LevelState, inventory: Option<f64>) -> MissingStop {
    match (level, inventory == Some(0.0)) {
        (LevelState::Ended, true) => MissingStop::ConfirmedCancel,
        (LevelState::Ended, false) => MissingStop::PlaceStop,
        (_, true) => MissingStop::CancelUnprotectedLevel,
        (_, false) => MissingStop::PlaceStopThenCancelLevel,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StopAction {
    Retry,
    /// It may exist, so it is looked up. The grid goes on: it pauses only when neither that nor a
    /// fresh list of the open orders says whether the stop is there (lead, 2026-12-30).
    LookUp,
    /// Keep any old stop, cancel the opening levels, place none and pause with
    /// `stopUnconfirmed`. `warn` when part of the fill has no other stop and the user must be
    /// told the position may be unprotected.
    PauseUnconfirmed {
        warn: bool,
    },
    /// The stop is proven not placed, a retry cannot help or has not, and nothing else
    /// protects this much of the fill: close that much and no more at market, reduce-only,
    /// then pause with `stopUnconfirmed` and tell the user (lead, 2026-12-28). A stop is often refused because price is already
    /// past it, so waiting only grows the loss. [`market_close`] answers a close that fails.
    CloseThenPause {
        size: f64,
    },
}

/// A separate stop that was not placed. `retries` counts those already made and `uncovered`
/// is the fill no other stop covers. Only a stop that a retry could place is retried: the
/// fill has no stop while it waits. An unknown outcome is looked up and never leads to a
/// close by itself.
pub fn separate_stop(placement: Placement, retries: u32, uncovered: Option<f64>) -> StopAction {
    match placement {
        Placement::Unknown => StopAction::LookUp,
        Placement::NotSent { retryable: true } | Placement::Expired | Placement::NeverLeft
            if retries < CLOSE_RETRIES =>
        {
            StopAction::Retry
        }
        Placement::NotSent { .. }
        | Placement::Expired
        | Placement::NeverLeft
        | Placement::PostOnlyCross
        | Placement::Rejected => {
            match uncovered {
                Some(size) if size > 0.0 => StopAction::CloseThenPause { size },
                // An amount that is not known cannot be closed safely.
                _ => StopAction::PauseUnconfirmed {
                    warn: uncovered != Some(0.0),
                },
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseAction {
    Retry,
    /// Resting closing orders already use the position: cancel them, then retry.
    CancelClosingLevelsThenRetry,
    /// Send no further close. Any venue stops stay and the user is told to check the
    /// position. After [`StopAction::CloseThenPause`] that fill has no stop, so the grid
    /// still pauses with `stopUnconfirmed`, and the user sees the unprotected size first, then
    /// why the stop and the close failed.
    KeepStopsAndTellUser,
}

/// A market close that did not go through, at the loss limit or for a refused stop. `retries` counts those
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
                separate_stop(Placement::Unknown, count, Some(0.0)),
                StopAction::LookUp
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
        assert_eq!(stop_gone(Ended, Some(0.0)), MissingStop::ConfirmedCancel);
        for open in [Some(0.5), None] {
            assert_eq!(stop_gone(Ended, open), MissingStop::PlaceStop);
            for level in [Resting, Unknown] {
                assert_eq!(
                    stop_gone(level, open),
                    MissingStop::PlaceStopThenCancelLevel
                );
            }
        }
        for level in [Resting, Unknown] {
            assert_eq!(
                stop_gone(level, Some(0.0)),
                MissingStop::CancelUnprotectedLevel
            );
        }
    }

    #[test]
    fn silence_about_an_attached_stop_never_places_a_second_one() {
        for (done, ms) in SETTLE_CHECKS_MS.into_iter().enumerate() {
            assert_eq!(
                attached_stop_unconfirmed(done, Some(0.1)),
                AttachedStop::LookUpAfter { ms }
            );
        }
        for (filled, warn) in [(Some(0.0), false), (Some(0.1), true), (None, true)] {
            assert_eq!(
                attached_stop_unconfirmed(4, filled),
                AttachedStop::CancelLevelAndPause { warn }
            );
        }
        // A fill that lands during that cancel still gets no second stop.
        assert_eq!(
            protect_after_cancel(Some(0.4), true),
            AfterCancel::PauseAndWarn
        );
    }

    #[test]
    fn a_stop_proven_absent_is_replaced_for_the_filled_part() {
        assert_eq!(attached_stop_absent(Some(0.0)), AttachedStop::CancelLevel);
        for filled in [Some(0.1), None] {
            assert_eq!(
                attached_stop_absent(filled),
                AttachedStop::CancelLevelAndPlaceStop
            );
        }
    }

    #[test]
    fn a_fill_that_lands_before_the_cancel_still_gets_a_stop() {
        // Nothing had filled when the cancel was decided; 0.4 had when it settled.
        assert_eq!(
            stop_gone(LevelState::Resting, uncovered(0.0, 0.0, 0.1)),
            MissingStop::CancelUnprotectedLevel
        );
        assert_eq!(
            protect_after_cancel(uncovered(0.4, 0.0, 0.1), false),
            AfterCancel::PlaceStop { size: 0.4 }
        );
        // A stop sized to the earlier fill leaves the later part.
        assert_eq!(
            protect_after_cancel(uncovered(0.7, 0.4, 0.1), false),
            AfterCancel::PlaceStop { size: 0.3 }
        );
        assert_eq!(
            protect_after_cancel(uncovered(0.4, 0.4, 0.1), false),
            AfterCancel::Covered
        );
        assert_eq!(
            protect_after_cancel(uncovered(f64::NAN, 0.0, 0.1), false),
            AfterCancel::PauseAndWarn
        );
    }

    #[test]
    fn a_fill_is_never_closed_twice() {
        // 0.5 of a level fills and its stop is refused, so 0.5 is closed. No answer comes.
        assert_eq!(
            separate_stop(Placement::Rejected, 0, uncovered(0.5, 0.0, 0.1)),
            StopAction::CloseThenPause { size: 0.5 }
        );
        assert_eq!(
            market_close(Placement::Unknown, 0, false),
            CloseAction::KeepStopsAndTellUser
        );
        // The cancel settles with 0.7 filled. The close sent counts as closed, and while it
        // is unanswered the other 0.2 gets no stop that could lead to a second close.
        let late = uncovered(0.7, 0.5, 0.1);
        assert_eq!(late, Some(0.2));
        assert_eq!(protect_after_cancel(late, true), AfterCancel::PauseAndWarn);
        // Even with the close wrongly left out of what is covered.
        assert_eq!(
            protect_after_cancel(uncovered(0.7, 0.0, 0.1), true),
            AfterCancel::PauseAndWarn
        );
        // Answered, only the late part is still to protect.
        assert_eq!(
            protect_after_cancel(late, false),
            AfterCancel::PlaceStop { size: 0.2 }
        );
    }

    #[test]
    fn an_unusable_amount_warns_and_sends_nothing() {
        for amount in [Some(f64::NAN), Some(-1.0), None] {
            assert_eq!(
                protect_after_cancel(amount, false),
                AfterCancel::PauseAndWarn
            );
            assert_eq!(
                separate_stop(Placement::Rejected, 0, amount),
                StopAction::PauseUnconfirmed { warn: true }
            );
        }
    }

    #[test]
    fn dust_is_not_a_fill() {
        assert_eq!(uncovered(1e-17, 0.0, 0.001), Some(0.0));
        assert_eq!(uncovered(1_000.3, 1_000.2, 0.001), Some(0.1));
        // A real fill finer than a lot is not dust.
        assert_eq!(uncovered(0.0004, 0.0, 0.001), Some(0.001));
        assert_eq!(uncovered(0.1, 0.4, 0.1), Some(0.0));
        assert_eq!(uncovered(0.1, -0.1, 0.1), None);
        assert_eq!(uncovered(0.1, 0.0, 0.0), None);
    }

    #[test]
    fn a_cancel_that_is_not_proven_keeps_the_level_live() {
        assert_eq!(
            level_cancel(CancelOutcome::Unconfirmed, false, true),
            CancelAction::Pause(StopReason::UnknownOutcome)
        );
        assert_eq!(
            level_cancel(CancelOutcome::Unconfirmed, true, false),
            CancelAction::KeepWatching
        );
        assert_eq!(
            level_cancel(CancelOutcome::AlreadyEnded, true, true),
            CancelAction::ReadOrder
        );
        assert_eq!(
            level_cancel(CancelOutcome::Unconfirmed, false, false),
            CancelAction::PauseUnprotected,
            "the user is told this level has no stop"
        );
        assert_eq!(
            level_cancel(CancelOutcome::Confirmed, false, false),
            CancelAction::Ended
        );
    }

    #[test]
    fn only_a_proven_refusal_closes_and_only_what_is_uncovered() {
        let pause = |warn| StopAction::PauseUnconfirmed { warn };
        let dropped = Placement::NotSent { retryable: true };
        for retries in 0..3 {
            assert_eq!(
                separate_stop(dropped, retries, Some(1.0)),
                StopAction::Retry
            );
        }
        // A retry cannot help the others, so they do not wait for one.
        for (refused, retries) in [
            (dropped, 3),
            (Placement::NotSent { retryable: false }, 0),
            (Placement::Rejected, 0),
            (Placement::PostOnlyCross, 0),
        ] {
            // An old stop covers 0.6 of a fill of 1.
            assert_eq!(
                separate_stop(refused, retries, uncovered(1.0, 0.6, 0.1)),
                StopAction::CloseThenPause { size: 0.4 }
            );
            assert_eq!(separate_stop(refused, retries, Some(0.0)), pause(false));
            assert_eq!(separate_stop(refused, retries, None), pause(true));
        }
        for open in [Some(0.4), None] {
            assert_eq!(
                separate_stop(Placement::Unknown, 3, open),
                StopAction::LookUp
            );
        }
    }

    #[test]
    fn a_close_proven_not_made_is_retried_three_times() {
        let refused = Placement::NotSent { retryable: false };
        for retries in 0..3 {
            assert_eq!(market_close(refused, retries, true), CloseAction::Retry);
            assert_eq!(
                market_close(Placement::Rejected, retries, true),
                CloseAction::CancelClosingLevelsThenRetry
            );
        }
        assert_eq!(
            market_close(Placement::Rejected, 0, false),
            CloseAction::Retry
        );
        assert_eq!(
            market_close(Placement::Rejected, 3, true),
            CloseAction::KeepStopsAndTellUser
        );
    }
}
