//! TS: enforcedRisk.ts, from `scaleLegs` through `enforceOpeningRisk`: the admission decision, the
//! exact-world opening check, the cap solve, the sends, and every refusal and advice text.

use std::borrow::Cow;
use std::rc::Rc;

use safe_cex_num::{
    js_number_string, js_to_precision, math_max, math_max_of, math_min, math_round,
    number_from_string, round_down_to_multiple, round_to_nearest_multiple_down,
    round_up_to_multiple,
};

use super::budget::{first_tick_past, listed_committed_loss};
use super::entry_stop::{
    cancellable_entries, cancellable_now, decide_entry_stop_amend, entry_stop_advice, may_rest,
    minimal_cancel, project_entry_stop_replacement, same_entry, without_cancelled_remainders,
    without_entries,
};
use super::exact::{ExactBudget, ExactOpening, ExactOptions, exact_venue_worlds};
use super::exposure::{
    classify_exposure, conversion_ready, costs_ready, entry_side_of, holds_position_on, is_hedged,
    is_working_opening_order, model_trade, pending_close_size, side_of_order, side_position,
    sum_sizes, valid_price, valid_size,
};
use super::{BeyondCause, EPSILON, EntrySource, LOSS_EPSILON, ModelOptions, TradeModel};
use crate::messages::{
    AdviceParams, AvailableSizeParams, CheckedAdviceParams, EntriesParams, EntryStopRepairParams,
    MarketAlternativeParams, MarketAlternativeWithStopParams, Message, MessageInfo, OpeningClosing,
    OpeningRefusedParams, RiskReasonParams, UnboundedTradeParams, WhyParams, risk_message,
};
use crate::settings::AccountPolicy;
use crate::types::{
    AllowWhy, Book, Candidate, CapDecision, ClassifyOptions, Decision, EntryStopAmend, Exposure,
    FitsDecision, GateMode, Leg, Literal, Market, NotSentOutcome, Order, OrderSide, OrderStatus,
    OrderType, Outcome, PerSide, PositionSide, Refusal, RefuseDecision, Send as OrderSend,
    SendReserve, SentOutcome, StopEditDecision, StopState, UnknownBracketEntry, Warning,
};
/// `Pick<EnforcedRiskExposure, 'reducingSize' | 'openingSize'>` (`pickSizes`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Sizes {
    pub(crate) reducing_size: f64,
    pub(crate) opening_size: f64,
}

/// `Pick<TradeModel, 'committedLoss' | 'maxLoss'>`, as `refusal` reads it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Losses {
    pub(crate) committed_loss: f64,
    pub(crate) max_loss: f64,
}

/// `decideWithBracketOnly` / `decideWithBracket`'s result. `blocker_advice` is present only from
/// `decideWithBracket` (TS reads it with `'blockerAdvice' in result`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BracketedDecision {
    pub(crate) decision: Decision,
    /// `bracketStop?: number | null`.
    pub(crate) bracket_stop: Option<Option<f64>>,
    pub(crate) refusal_advice: Option<String>,
    pub(crate) blocker_advice: Option<Message>,
}

/// `openingBlockerAdvice`'s result.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BlockerAdvice {
    pub(crate) message: Message,
    pub(crate) cancel: Option<Vec<UnknownBracketEntry>>,
    pub(crate) repair: bool,
}

/// `checkedOpeningAdvice`'s result.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CheckedAdvice {
    pub(crate) message: String,
    pub(crate) entries: Option<Vec<UnknownBracketEntry>>,
}

/// TS: ClosingDenied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClosingDenied {
    Taken,
    Resting,
    NoReduceOnly,
}

/// Opening refusals the venue's listed worlds may clear.
pub(crate) const EXACT_OPENING_CLEARS: [Refusal; 5] = [
    Refusal::BeyondLastStop,
    Refusal::OverRisked,
    Refusal::ExceedsMaxLoss,
    Refusal::NotFullyStopped,
    Refusal::NeedsAttachedStop,
];

pub(crate) const OVER_RISKED_WAY_OUT: &str = "Reducing or closing the position still works.";
pub(crate) const WAITING_FILL_TEXT: &str =
    "a fill is waiting for the position to update; retry once it does.";
pub(crate) const WAITING_ORDER_TEXT: &str =
    "an order is still pending; retry once its outcome arrives.";

/// TS: REFUSAL_TEXT.
pub(crate) fn refusal_base_text(reason: Refusal) -> &'static str {
    match reason {
        Refusal::NoStop => "The trade has no stop loss.",
        Refusal::NotFullyStopped => "Part of the position has no stop loss.",
        Refusal::NeedsAttachedStop => "Every stop is sized, so new size needs its own stop loss.",
        Refusal::OverRisked => "The trade already risks more than the max loss.",
        Refusal::ExceedsMaxLoss => {
            "Even the smallest size would take this trade past its max loss."
        }
        Refusal::BeyondLastStop => {
            "This order or a resting entry would fill past the last stop loss, with no stop to close it."
        }
        Refusal::RestingNeedsStop => {
            "This venue can't attach a stop loss to a resting order of this type."
        }
        Refusal::UnknownSize => {
            "A position or order size cannot be read. Retry when the data returns."
        }
        Refusal::PositionsNotLoaded => "Positions have not loaded. Retry when they have.",
        Refusal::NoPrice => "There is no price to measure the risk at. Retry when prices return.",
        Refusal::InvalidFeeOrBuffer => {
            "The market's taker fee or the safety buffer is invalid. Check the safety buffer in Trading settings."
        }
        Refusal::UnknownBracket => {
            "A resting entry's stop loss cannot be read, so its risk cannot be measured. Cancel that entry."
        }
        Refusal::PastMarket => {
            "A stop loss on this side is past the market and fires at once. Retry when the position updates."
        }
        Refusal::OwnStopWrongSide => {
            "Your stop loss is on the wrong side of the entry price, so it doesn't protect this trade."
        }
    }
}

/// TS: AUTO_STOP_REFUSAL_TEXT. What replaces `refusal_base_text` where auto stop loss places the stops.
pub(crate) fn auto_stop_refusal_text(reason: Refusal) -> Option<&'static str> {
    match reason {
        Refusal::NoStop => {
            Some("Auto stop loss hasn’t placed this trade’s stop yet. Try again once it’s placed.")
        }
        Refusal::NotFullyStopped => Some(
            "Auto stop loss is still covering the rest of the position. Try again once it’s covered.",
        ),
        Refusal::NeedsAttachedStop => Some(
            "Every stop is sized, and this order can’t carry auto stop loss’s stop. Turn auto stop loss off to manage this order’s stop yourself.",
        ),
        Refusal::RestingNeedsStop => {
            Some("Auto stop loss can’t attach its stop to this resting order yet.")
        }
        _ => None,
    }
}

/// `x?.long` / `x?.short` of a per-side record.
pub(crate) fn per_side(record: Option<&PerSide>, side: PositionSide) -> Option<f64> {
    record.and_then(|record| match side {
        PositionSide::Long => record.long,
        PositionSide::Short => record.short,
    })
}

/// `market.isSpot || market.option`, for truthiness.
pub(crate) fn not_enforced_market(market: &Market) -> bool {
    let option = match &market.option {
        None | Some(serde_json::Value::Null) | Some(serde_json::Value::Bool(false)) => false,
        Some(serde_json::Value::Number(n)) => n.as_f64().is_some_and(|n| n != 0.0),
        Some(serde_json::Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    };
    market.is_spot == Some(true) || option
}

fn plain(decision: Decision) -> BracketedDecision {
    BracketedDecision {
        decision,
        bracket_stop: None,
        refusal_advice: None,
        blocker_advice: None,
    }
}

fn refused(
    reason: Refusal,
    exposure: Sizes,
    model: Option<Losses>,
    entries: Option<&[UnknownBracketEntry]>,
) -> Decision {
    Decision::Refuse(refusal(reason, exposure, model, entries))
}

fn is_long(side: PositionSide) -> bool {
    side == PositionSide::Long
}

fn plural<'a, T>(items: &[T], one: &'a str, many: &'a str) -> &'a str {
    if items.len() == 1 { one } else { many }
}

/// Where a row fills: a trigger entry with a limit fills at the worse of the two.
pub(crate) fn fill_price_of(row: &Order, side: PositionSide) -> f64 {
    match row
        .extra
        .as_ref()
        .and_then(|extra| extra.conditional_order_price)
    {
        Some(limit) if valid_price(Some(limit)) => {
            if is_long(side) {
                math_min(row.price, limit)
            } else {
                math_max(row.price, limit)
            }
        }
        _ => row.price,
    }
}

/// The stop one tick past `fill` on the loss side.
pub(crate) fn stop_tick_past_fill(fill: f64, tick: f64, side: PositionSide) -> f64 {
    if is_long(side) {
        round_down_to_multiple(fill - tick, tick)
    } else {
        round_up_to_multiple(fill + tick, tick)
    }
}

/// TS: scaleLegs.
pub(crate) fn scale_legs(legs: &[Leg], factor: f64) -> Vec<Leg> {
    legs.iter()
        .map(|leg| Leg {
            native_size: leg.native_size * factor,
            ..leg.clone()
        })
        .collect()
}

/// TS: refusal. `model` carries the losses only when the model is finite; entries only for
/// `unknownBracket` / `beyondLastStop`.
pub(crate) fn refusal(
    reason: Refusal,
    exposure: Sizes,
    model: Option<Losses>,
    unknown_bracket_entries: Option<&[UnknownBracketEntry]>,
) -> RefuseDecision {
    let (committed_loss, max_loss) = match model {
        Some(model) if model.committed_loss.is_finite() => {
            (Some(model.committed_loss), Some(model.max_loss))
        }
        _ => (None, None),
    };
    let entries = match unknown_bracket_entries {
        Some(entries)
            if matches!(reason, Refusal::UnknownBracket | Refusal::BeyondLastStop)
                && !entries.is_empty() =>
        {
            Some(entries.to_vec())
        }
        _ => None,
    };
    RefuseDecision {
        reason,
        reducing_size: exposure.reducing_size,
        opening_size: exposure.opening_size,
        committed_loss,
        max_loss,
        warning: None,
        unknown_bracket_entries: entries,
    }
}

/// TS: decideEnforcedRisk. The single admission decision (§5).
pub fn decide_enforced_risk(book: &Book, candidate: &Candidate) -> Decision {
    decide_with_bracket(book, candidate, GateMode::Cap, true).decision
}

/// TS: canSendOpening.
pub(crate) fn can_send_opening(decision: &Decision, mode: GateMode) -> bool {
    match decision {
        Decision::Allow { .. } | Decision::Fits(_) => true,
        Decision::Cap(cap) => mode == GateMode::Cap && cap.available_size > 0.0,
        Decision::Refuse(_) => false,
    }
}

/// TS: executesAtOnce. Every leg executes at once (market, no trigger).
pub(crate) fn executes_at_once(candidate: &Candidate) -> bool {
    candidate
        .legs
        .iter()
        .all(|leg| leg.market_filled && leg.trigger.is_none())
}

/// TS: decideWithBracketOnly. The decision and an admitted opening part's own bracket. TS defaults:
/// `mode` 'cap', `verdictOnly` false.
pub(crate) fn decide_with_bracket_only(
    book: &Book,
    candidate: &Candidate,
    mode: GateMode,
    verdict_only: bool,
) -> BracketedDecision {
    let candidate = &*with_planned_at_fill(book, candidate);
    let decision = exact_opening(
        book,
        candidate,
        decide_opening(book, candidate, mode, verdict_only),
        verdict_only,
    );
    if !matches!(decision, Decision::Fits(_) | Decision::Cap(_)) {
        return plain(decision);
    }
    if valid_price(candidate.attached_stop) {
        return BracketedDecision {
            bracket_stop: Some(candidate.attached_stop),
            ..plain(decision)
        };
    }
    let side = side_of_order(candidate.side);
    let position = side_position(book, side);
    let (AccountPolicy::Enforced(policy), Some(position)) = (&book.policy, position) else {
        return plain(decision);
    };
    let planned = per_side(book.planned_stops.as_ref(), side);
    let model = model_trade(book, side, policy, &position, &ModelOptions::default());
    let planned_bracket = if model.stop_state == StopState::Planned && valid_price(planned) {
        planned
    } else {
        None
    };
    if model.stop_state == StopState::None {
        return plain(decision);
    }
    // an at-once rider is part of the position before anything can flatten it; a resting one carries the riding bracket
    if executes_at_once(candidate) {
        return BracketedDecision {
            bracket_stop: Some(planned_bracket),
            ..plain(decision)
        };
    }
    let carried = planned_bracket.or(model.riding_bracket);
    if let Some(carried) = carried.filter(|carried| valid_price(Some(*carried))) {
        let long = is_long(side);
        let first = candidate.legs.first().map_or(f64::NAN, |leg| leg.price);
        let deepest = candidate.legs.iter().fold(first, |price, leg| {
            if long {
                math_min(price, leg.price)
            } else {
                math_max(price, leg.price)
            }
        });
        if if long {
            carried >= deepest
        } else {
            carried <= deepest
        } {
            let bracket = first_tick_past(deepest, book.ctx.market.precision.price, long);
            if !valid_price(Some(bracket)) {
                let sizes = pick_sizes(&exposure_of(book, candidate));
                return plain(refused(Refusal::NoPrice, sizes, None, None));
            }
            let priced = Candidate {
                attached_stop: Some(bracket),
                ..candidate.clone()
            };
            let corrected = decide_with_bracket_only(book, &priced, mode, false);
            let Decision::Refuse(refusal) = &corrected.decision else {
                return corrected;
            };
            let advice = format!(
                "{}{}",
                if book.auto_stop_loss {
                    ""
                } else {
                    "A resting entry needs a stop loss strictly past its limit. "
                },
                refusal_text(
                    refusal.reason,
                    refusal.unknown_bracket_entries.as_deref(),
                    book.auto_stop_loss
                )
            );
            return BracketedDecision {
                refusal_advice: Some(advice),
                ..corrected
            };
        }
        return BracketedDecision {
            bracket_stop: Some(Some(carried)),
            ..plain(decision)
        };
    }
    // unreachable (a rider rides a venue stop, which sets the bracket); never send a resting entry with no stop
    let sizes = pick_sizes(&exposure_of(book, candidate));
    plain(refused(Refusal::NoStop, sizes, None, None))
}

/// TS: decideWithBracket. TS defaults: `mode` 'cap', `checkAdds` true.
pub(crate) fn decide_with_bracket(
    book: &Book,
    candidate: &Candidate,
    mode: GateMode,
    check_adds: bool,
) -> BracketedDecision {
    let candidate = &*with_planned_at_fill(book, candidate);
    let outcome = decide_with_bracket_only(book, candidate, mode, false);
    if outcome.refusal_advice.is_some() {
        return outcome;
    }
    let Decision::Refuse(strict) = &outcome.decision else {
        return outcome;
    };
    let side = side_of_order(candidate.side);
    // Add advice only at the public boundary; repair and cancel probes run the same decision without re-entering advice.
    let mut decision = strict.clone();
    if let (Some(entries), Some(_), false) = (
        &strict.unknown_bracket_entries,
        &book.entry_stop_replacement_of,
        book.auto_stop_loss,
    ) {
        decision.unknown_bracket_entries = Some(entry_stop_advice(book, side, entries, candidate));
    }
    let blocker_advice = if decision.reason == Refusal::BeyondLastStop {
        let has_metadata = decision
            .unknown_bracket_entries
            .as_ref()
            .is_some_and(|entries| !entries.is_empty());
        opening_blocker_advice(book, candidate, mode, has_metadata)
    } else {
        None
    };
    let advice = if blocker_advice
        .as_ref()
        .is_some_and(|blocker| blocker.cancel.is_some() || blocker.repair)
    {
        None
    } else {
        checked_opening_advice(book, candidate, &Decision::Refuse(decision.clone()))
    };
    // auto stop loss offers no repair: a checked cancel words the refusal instead, and the decision stays the same
    let instead_of_repair = if book.auto_stop_loss
        && blocker_advice
            .as_ref()
            .is_some_and(|blocker| blocker.repair)
    {
        checked_opening_advice(book, candidate, &Decision::Refuse(decision.clone()))
            .filter(|checked| checked.entries.is_some())
    } else {
        None
    };
    let waiting = advice.as_ref().is_some_and(|advice| {
        advice.message == WAITING_FILL_TEXT || advice.message == WAITING_ORDER_TEXT
    });
    let flat = side_position(book, side).map_or(1.0, |position| position.native_size) <= 0.0;
    // Flat, the decision names only the cancellation its message offers; heard-fill wait metadata stays.
    let unverified = flat
        && decision.reason == Refusal::BeyondLastStop
        && decision
            .unknown_bracket_entries
            .as_ref()
            .is_some_and(|entries| entries.iter().any(|entry| !entry.filled));
    let named = blocker_advice
        .as_ref()
        .and_then(|blocker| blocker.cancel.clone())
        .or_else(|| advice.as_ref().and_then(|advice| advice.entries.clone()))
        .or_else(|| {
            if unverified {
                None
            } else {
                decision.unknown_bracket_entries.clone()
            }
        });
    let published = RefuseDecision {
        unknown_bracket_entries: named,
        ..decision
    };
    // a checked cancel, or waiting for a fill or send, is the one instruction for this order: the warning would add another
    let single = blocker_advice
        .as_ref()
        .and_then(|blocker| blocker.cancel.as_ref())
        .is_some_and(|cancel| !cancel.is_empty())
        || advice
            .as_ref()
            .and_then(|advice| advice.entries.as_ref())
            .is_some_and(|entries| !entries.is_empty())
        || waiting;
    let warned = if single {
        RefuseDecision {
            warning: None,
            ..published
        }
    } else if check_adds {
        checked_warning(book, candidate, published)
    } else {
        published
    };
    let advice_entries = advice
        .as_ref()
        .is_some_and(|advice| advice.entries.is_some());
    if let Some(blocker) = blocker_advice
        && !advice_entries
        && !waiting
    {
        if let Some(cancel) = instead_of_repair {
            return BracketedDecision {
                decision: Decision::Refuse(warned),
                refusal_advice: Some(cancel.message),
                ..outcome
            };
        }
        return BracketedDecision {
            decision: Decision::Refuse(warned),
            blocker_advice: Some(blocker.message),
            ..outcome
        };
    }
    match advice {
        Some(advice) => BracketedDecision {
            refusal_advice: Some(advice.message),
            decision: Decision::Refuse(warned),
            ..outcome
        },
        None => BracketedDecision {
            decision: Decision::Refuse(warned),
            ..outcome
        },
    }
}

/// TS: checkedWarning. At the public boundary only, the warning offers the entry stops admitted as adds.
pub(crate) fn checked_warning(
    book: &Book,
    candidate: &Candidate,
    decision: RefuseDecision,
) -> RefuseDecision {
    let AccountPolicy::Enforced(policy) = &book.policy else {
        return decision;
    };
    if decision.warning.is_none() {
        return decision;
    }
    let side = exposure_of(book, candidate).opening_side;
    let Some(position) = side_position(book, side) else {
        return decision;
    };
    // the same model decideOpening warned from
    let mut before = model_trade(book, side, policy, &position, &ModelOptions::default());
    if before.stop_state == StopState::None
        && valid_price(candidate.attached_stop)
        && before.unknown.is_none()
        && !before.committed_loss.is_finite()
    {
        before = model_trade(
            book,
            side,
            policy,
            &position,
            &ModelOptions {
                attached_stop: candidate.attached_stop,
                ..ModelOptions::default()
            },
        );
    }
    let cancellable = cancellable_now(book, side);
    match unbounded_trade_warning(&before, book, side, true, Some(&*cancellable)) {
        Some(warning) => RefuseDecision {
            warning: Some(warning),
            ..decision
        },
        None => decision,
    }
}

/// TS: fillNearestStop. Where the leg fills: at the market or its trigger, or at its limit where that is nearer the
/// stop.
fn fill_nearest_stop(leg: &Leg, reference: f64, is_long: bool) -> f64 {
    let from = leg.trigger.unwrap_or(reference);
    match (leg.market_filled, is_long) {
        (true, _) => from,
        (false, true) => math_min(from, leg.price),
        (false, false) => math_max(from, leg.price),
    }
}

/// TS: isOnLossSide. Whether `stop` sits strictly on the loss side of the market, as a planned stop must: one at or
/// past it fires at once and protects nothing (TEAL-1281). A trigger ahead of the market is judged where it fills.
fn is_on_loss_side(stop: f64, reference: f64, legs: &[Leg], is_long: bool) -> bool {
    legs.iter().all(|leg| {
        let fill = fill_nearest_stop(leg, reference, is_long);
        if is_long {
            stop < math_max(reference, fill)
        } else {
            stop > math_min(reference, fill)
        }
    })
}

/// TS: fillsPastOwnStop. Whether a leg fills only at or past the order's own stop. The walk sees that flat; beside an
/// open position's stop it prices the leg at the farther of the two, though the order's own stop closes nothing.
fn fills_past_own_stop(stop: f64, reference: f64, legs: &[Leg], is_long: bool) -> bool {
    legs.iter().any(|leg| {
        let fill = fill_nearest_stop(leg, reference, is_long);
        leg.native_size != 0.0 && if is_long { fill <= stop } else { fill >= stop }
    })
}

/// TS: plannedAtFill. Flat, the planned stop of an entry whose trigger is ahead of the market, where it sits past the
/// market yet on the loss side of the fill: nothing is held at the market before the entry fills.
fn planned_at_fill(book: &Book, candidate: &Candidate) -> Option<f64> {
    let side = side_of_order(candidate.side);
    let is_long = side == PositionSide::Long;
    let planned = per_side(book.planned_stops.as_ref(), side)?;
    let reference = book.reference_price?;
    if valid_price(candidate.attached_stop)
        || !valid_price(Some(planned))
        || !valid_price(Some(reference))
        || side_position(book, side).is_none_or(|position| position.native_size != 0.0)
    {
        return None;
    }
    let at_market = if is_long {
        planned < reference
    } else {
        planned > reference
    };
    (!at_market && is_on_loss_side(planned, reference, &candidate.legs, is_long)).then_some(planned)
}

/// TS: withPlannedAtFill. Such a plan is sent attached to the order, so it is decided as the order's own stop.
fn with_planned_at_fill<'a>(book: &Book, candidate: &'a Candidate) -> Cow<'a, Candidate> {
    match planned_at_fill(book, candidate) {
        Some(planned) if book.attached_stop_on_resting => Cow::Owned(Candidate {
            attached_stop: Some(planned),
            ..candidate.clone()
        }),
        _ => Cow::Borrowed(candidate),
    }
}

/// TS: decideOpening. TS defaults: `mode` 'cap', `verdictOnly` false.
pub(crate) fn decide_opening(
    book: &Book,
    candidate: &Candidate,
    mode: GateMode,
    verdict_only: bool,
) -> Decision {
    let ctx = &book.ctx;
    let policy = match &book.policy {
        AccountPolicy::Off => {
            return Decision::Allow {
                why: AllowWhy::ModeOff,
            };
        }
        AccountPolicy::Exempt => {
            return Decision::Allow {
                why: AllowWhy::Exempt,
            };
        }
        AccountPolicy::Enforced(policy) => policy,
    };
    if not_enforced_market(&ctx.market) {
        return Decision::Allow {
            why: AllowWhy::NotEnforcedMarket,
        };
    }
    // R3 needs no size; anything else with an unreadable leg is never sized, sent or dropped
    let sized = !candidate.legs.is_empty()
        && candidate
            .legs
            .iter()
            .all(|leg| valid_size(Some(leg.native_size)));
    if !sized && candidate.reduce_only != Some(true) && candidate.closes_position != Some(true) {
        let none = Sizes {
            reducing_size: 0.0,
            opening_size: 0.0,
        };
        return refused(Refusal::UnknownSize, none, None, None);
    }

    let exposure = exposure_of(book, candidate);
    let sizes = pick_sizes(&exposure);
    if exposure.opening_size <= 0.0 && !exposure.unknown {
        return Decision::Allow {
            why: AllowWhy::Reducing,
        };
    }
    if !book.positions_loaded {
        return refused(Refusal::PositionsNotLoaded, sizes, None, None);
    }
    if exposure.unknown {
        return refused(Refusal::UnknownSize, sizes, None, None);
    }
    if !valid_price(book.reference_price)
        || !conversion_ready(ctx)
        || candidate.legs.iter().any(|leg| {
            !valid_price(Some(leg.price))
                || leg
                    .trigger
                    .is_some_and(|trigger| !valid_price(Some(trigger)))
        })
    {
        return refused(Refusal::NoPrice, sizes, None, None);
    }
    if !costs_ready(ctx, policy) {
        return refused(Refusal::InvalidFeeOrBuffer, sizes, None, None);
    }
    let side = exposure.opening_side;
    let Some(position) = side_position(book, side) else {
        return refused(Refusal::UnknownSize, sizes, None, None);
    };

    let has_attached = valid_price(candidate.attached_stop);
    let mut before = model_trade(book, side, policy, &position, &ModelOptions::default());
    // flat with no stop, resting entries are priced only beside a bracket: the one this order brings
    let attached_before = before.stop_state == StopState::None
        && has_attached
        && before.unknown.is_none()
        && !before.committed_loss.is_finite();
    if attached_before {
        before = model_trade(
            book,
            side,
            policy,
            &position,
            &ModelOptions {
                attached_stop: candidate.attached_stop,
                ..ModelOptions::default()
            },
        );
    }
    if let Some(unknown) = before.unknown {
        return refused(
            unknown.into(),
            sizes,
            None,
            before.unknown_bracket_entries.as_deref(),
        );
    }
    // what the budget reads (TEAL-525): the venue's listed worst where the strict walk reads over and they are listed
    let before_read = if attached_before {
        Losses {
            committed_loss: before.committed_loss,
            max_loss: before.max_loss,
        }
    } else {
        Losses {
            committed_loss: listed_committed_loss(book, side, policy, &position, &before, None),
            max_loss: before.max_loss,
        }
    };
    let listed_below = before_read.committed_loss < before.committed_loss;
    // a resting entry no stop covers makes the trade's loss unbounded; where every listed world is bounded, the
    // opening's own walk below decides
    if before.entries_beyond_last_stop > 0 && !listed_below {
        let mut entries = before.beyond_unknown_entries.clone();
        let some_resting = entries
            .as_ref()
            .is_some_and(|entries| entries.iter().any(|entry| !entry.filled));
        if position.native_size <= 0.0 && some_resting {
            // Check exactly the named set, every layer of each named order, and only orders the trader can cancel.
            let named = entries.clone().unwrap_or_default();
            let ids: Vec<&String> = named
                .iter()
                .filter_map(|entry| entry.order_id.as_ref())
                .collect();
            let layers: Vec<Rc<BeyondCause>> = before
                .resting
                .iter()
                .flatten()
                .filter(|leg| {
                    named.iter().any(|entry| same_entry(entry, &leg.named))
                        || leg
                            .named
                            .order_id
                            .as_ref()
                            .is_some_and(|id| ids.contains(&id))
                })
                .cloned()
                .collect();
            let cancellable = cancellable_entries(book, side);
            let actionable = named.iter().all(|entry| {
                entry.filled
                    || (entry.order_id.is_some()
                        && layers.iter().any(|leg| {
                            same_entry(entry, &leg.named)
                                && may_rest(book, leg)
                                && cancellable.iter().any(|other| same_entry(other, entry))
                        }))
            });
            let projected = without_cancelled_remainders(book, &layers);
            // Every recursive recheck must remove an entry; possible fills may leave the projection unchanged.
            let extra_len = |book: &Book| book.extra_entries.as_ref().map_or(0, Vec::len);
            let removed = projected.orders.len() < book.orders.len()
                || extra_len(&projected) < extra_len(book);
            if !actionable
                || !removed
                || !can_send_opening(&decide_opening(&projected, candidate, mode, false), mode)
            {
                entries = None;
            }
        } else if position.native_size <= 0.0
            && entries.as_ref().is_some_and(|entries| !entries.is_empty())
            && matches!(
                decide_opening(
                    &without_entries(book, before.beyond_causes.as_deref().unwrap_or(&[])),
                    candidate,
                    GateMode::Cap,
                    false,
                ),
                Decision::Refuse(_)
            )
        {
            // Heard fills carry reconciliation advice, not an instruction to cancel them.
            entries = None;
        }
        let cancellable = cancellable_now(book, side);
        let warning = unbounded_trade_warning(&before, book, side, false, Some(&*cancellable));
        return Decision::Refuse(RefuseDecision {
            warning,
            ..refusal(Refusal::BeyondLastStop, sizes, None, entries.as_deref())
        });
    }
    // flat, an order bringing its own stop is priced with every entry at the farthest bracket among them
    if before.stop_state == StopState::None && !(has_attached && before.committed_loss.is_finite())
    {
        // the venue, not the stop, is what refuses a plan that is valid where the entry fills
        let reason = match planned_at_fill(book, candidate) {
            Some(_) => Refusal::RestingNeedsStop,
            None => Refusal::NoStop,
        };
        return refused(reason, sizes, None, None);
    }
    if let (true, Some(stop), Some(reference)) =
        (has_attached, candidate.attached_stop, book.reference_price)
        && !is_on_loss_side(stop, reference, &candidate.legs, side == PositionSide::Long)
    {
        return refused(Refusal::OwnStopWrongSide, sizes, None, None);
    }
    if before.stop_state == StopState::Partially {
        return refused(Refusal::NotFullyStopped, sizes, None, None);
    }
    if before_read.committed_loss > before.max_loss + LOSS_EPSILON {
        return refused(Refusal::OverRisked, sizes, Some(before_read), None);
    }
    // a resting order with no stop of its own is sent with a bracket the host attaches; where it cannot attach one,
    // only an at-once order may go without its own
    let rests = !executes_at_once(candidate);
    let carry_bracket = !has_attached && rests;
    if (carry_bracket && !book.attached_stop_on_resting)
        || (rests
            && book
                .entry_stop_refused
                .is_some_and(|refused| refused.resting))
    {
        return refused(Refusal::RestingNeedsStop, sizes, Some(before_read), None);
    }

    let opening_legs = scale_legs(
        &candidate.legs,
        exposure.opening_size / sum_sizes(&candidate.legs),
    );
    let with_candidate = |legs: Vec<Leg>| {
        model_trade(
            book,
            side,
            policy,
            &position,
            &ModelOptions {
                candidate_legs: Some(legs),
                attached_stop: candidate.attached_stop,
                own_stop: candidate.own_stop,
                carry_bracket,
                ..ModelOptions::default()
            },
        )
    };
    let after = with_candidate(opening_legs.clone());
    // an entry the walk cannot place is never priced as anything, whatever the candidate's close leaves open
    if let Some(unknown) = after.unknown {
        return refused(
            unknown.into(),
            sizes,
            Some(before_read),
            after.unknown_bracket_entries.as_deref(),
        );
    }
    if let (true, Some(stop), Some(reference)) =
        (has_attached, candidate.attached_stop, book.reference_price)
        && fills_past_own_stop(stop, reference, &candidate.legs, side == PositionSide::Long)
    {
        return refused(Refusal::OwnStopWrongSide, sizes, Some(before_read), None);
    }
    // the candidate's own bracket may also leave a resting entry with nothing to close it
    if after.candidate_beyond_last_stop || after.entries_beyond_last_stop > 0 {
        return refused(
            Refusal::BeyondLastStop,
            sizes,
            Some(before_read),
            after.beyond_unknown_entries.as_deref(),
        );
    }
    if !after.committed_loss.is_finite() {
        let reason = if before.stop_state == StopState::SizedLadder {
            Refusal::NeedsAttachedStop
        } else {
            Refusal::NotFullyStopped
        };
        return refused(reason, sizes, Some(before_read), None);
    }
    if after.committed_loss <= after.max_loss + LOSS_EPSILON {
        return Decision::Fits(FitsDecision {
            reducing_size: sizes.reducing_size,
            opening_size: sizes.opening_size,
            committed_loss: after.committed_loss,
            max_loss: after.max_loss,
        });
    }

    let Some(lot_step) = book.lot_step.filter(|step| valid_price(Some(*step))) else {
        return refused(Refusal::UnknownSize, sizes, Some(before_read), None);
    };
    if verdict_only {
        return refused(Refusal::ExceedsMaxLoss, sizes, Some(before_read), None);
    }
    let available_size = solve_available_size(
        exposure.opening_size,
        lot_step,
        after.max_loss,
        before.committed_loss,
        &|size| with_candidate(scale_legs(&opening_legs, size / exposure.opening_size)),
    );
    if available_size < lot_step - EPSILON {
        return refused(Refusal::ExceedsMaxLoss, sizes, Some(before_read), None);
    }
    Decision::Cap(CapDecision {
        reducing_size: sizes.reducing_size,
        opening_size: sizes.opening_size,
        available_size,
        committed_loss: before_read.committed_loss,
        max_loss: after.max_loss,
    })
}

/// TS: exactOpening. An opening the strict walk refuses or caps may fit in the listed worlds (TEAL-491):
/// one that fills at once, or a limit resting on the loss side with a stop. TS default: `verdictOnly` false.
#[allow(clippy::neg_cmp_op_on_partial_ord)] // JS `!(x > 0)`: NaN reads as not positive
pub(crate) fn exact_opening(
    book: &Book,
    candidate: &Candidate,
    decision: Decision,
    verdict_only: bool,
) -> Decision {
    let ctx = &book.ctx;
    let clears = match &decision {
        Decision::Cap(_) => true,
        Decision::Refuse(refusal) => EXACT_OPENING_CLEARS.contains(&refusal.reason),
        _ => false,
    };
    if !clears {
        return decision;
    }
    let AccountPolicy::Enforced(policy) = &book.policy else {
        return decision;
    };
    let rests = !executes_at_once(candidate);
    if (rests && !valid_price(candidate.attached_stop)) || !book.positions_loaded {
        return decision;
    }
    if !valid_price(book.reference_price) || !conversion_ready(ctx) || !costs_ready(ctx, policy) {
        return decision;
    }
    let exposure = exposure_of(book, candidate);
    if exposure.unknown || !(exposure.opening_size > 0.0) {
        return decision;
    }
    let side = exposure.opening_side;
    let Some(position) = side_position(book, side) else {
        return decision;
    };
    let sizes = pick_sizes(&exposure);
    let opening_legs = scale_legs(
        &candidate.legs,
        exposure.opening_size / sum_sizes(&candidate.legs),
    );
    let budget = ExactBudget::fresh();
    // under auto stop loss a bare resting order and one with its stop attached count the same (TEAL-1181)
    let both = [candidate.attached_stop, None];
    let brackets = if rests && !candidate.own_stop {
        &both[..]
    } else {
        &both[..1]
    };
    let worst_with = |legs: Vec<Leg>| -> Option<(f64, f64)> {
        let mut worst = (f64::NEG_INFINITY, f64::INFINITY);
        for &attached_stop in brackets {
            let opening = ExactOpening {
                legs: legs.clone(),
                attached_stop,
            };
            let exact = exact_venue_worlds(
                book,
                side,
                policy,
                &position,
                ExactOptions {
                    opening: Some(&opening),
                    budget: Some(&budget),
                    ..ExactOptions::default()
                },
            )?;
            let loss = math_max_of(exact.worlds.iter().map(|world| world.loss));
            worst = (
                math_max_of([worst.0, loss]),
                math_min(worst.1, exact.max_loss),
            );
        }
        Some(worst)
    };
    let whole = worst_with(opening_legs.clone());
    if let Some((loss, max_loss)) = whole
        && loss <= max_loss + LOSS_EPSILON
    {
        return Decision::Fits(FitsDecision {
            reducing_size: sizes.reducing_size,
            opening_size: sizes.opening_size,
            committed_loss: loss,
            max_loss,
        });
    }
    // a cap or an order too big stays one at every size the walk below could find; another refusal may become a cap
    let too_big = match &decision {
        Decision::Cap(_) => true,
        Decision::Refuse(refusal) => refusal.reason == Refusal::ExceedsMaxLoss,
        _ => false,
    };
    if (verdict_only && too_big) || budget.steps.get() <= 0 {
        return decision;
    }
    let Some(lot_step) = book.lot_step.filter(|step| valid_price(Some(*step))) else {
        return decision;
    };
    let size_of = |lots: f64| round_to_nearest_multiple_down(lots * lot_step, lot_step);
    let mut max_loss = whole.map(|(_, max_loss)| max_loss);
    // lo: the most lots known to fit, the strict cap's included; hi: the most that might
    let mut lo = match &decision {
        Decision::Cap(cap) => {
            math_round(round_to_nearest_multiple_down(cap.available_size, lot_step) / lot_step)
        }
        _ => 0.0,
    };
    let mut hi =
        math_round(round_to_nearest_multiple_down(exposure.opening_size, lot_step) / lot_step);
    while lo < hi {
        let mid = ((lo + hi) / 2.0).ceil();
        let at = worst_with(scale_legs(
            &opening_legs,
            size_of(mid) / exposure.opening_size,
        ));
        let fits = match at {
            Some((loss, at_max)) if loss <= at_max + LOSS_EPSILON => {
                max_loss = Some(at_max);
                Some(true)
            }
            // undefined once the budget is spent: no size past `lo` is then walked
            _ if budget.steps.get() <= 0 => None,
            _ => Some(false),
        };
        match fits {
            None => break,
            Some(true) => lo = mid,
            Some(false) => hi = mid - 1.0,
        }
    }
    let available_size = if lo > 0.0 { size_of(lo) } else { 0.0 };
    let capped_at = match &decision {
        Decision::Cap(cap) => Some(cap.available_size),
        _ => None,
    };
    let Some(max_loss) = max_loss else {
        return decision;
    };
    if available_size < lot_step - EPSILON || capped_at.is_some_and(|cap| available_size <= cap) {
        return decision;
    }
    let before = exact_venue_worlds(
        book,
        side,
        policy,
        &position,
        ExactOptions {
            budget: Some(&budget),
            ..ExactOptions::default()
        },
    );
    let committed_loss = match before {
        None => match &decision {
            Decision::Cap(cap) => cap.committed_loss,
            Decision::Refuse(refusal) => refusal.committed_loss.unwrap_or(f64::INFINITY),
            _ => f64::INFINITY,
        },
        Some(before) => math_max_of(before.worlds.iter().map(|world| world.loss)),
    };
    Decision::Cap(CapDecision {
        reducing_size: sizes.reducing_size,
        opening_size: sizes.opening_size,
        available_size,
        committed_loss,
        max_loss,
    })
}

/// TS: exposureOf. The gate's split, with one-way pending closes.
pub(crate) fn exposure_of(book: &Book, candidate: &Candidate) -> Exposure {
    let pending_closes = if is_hedged(&book.positions) {
        0.0
    } else {
        pending_close_size(book, candidate.side)
    };
    classify_exposure(
        candidate,
        &book.positions,
        &book.ctx.market,
        &ClassifyOptions {
            pending_closes: Some(pending_closes),
            reduce_only_market: Some(book.reduce_only_market),
        },
    )
}

/// TS: pickSizes.
pub(crate) fn pick_sizes(exposure: &Exposure) -> Sizes {
    Sizes {
        reducing_size: exposure.reducing_size,
        opening_size: exposure.opening_size,
    }
}

/// TS: solveAvailableSize. Bisection over whole lots seeded by the average cost (§4.2).
#[allow(clippy::neg_cmp_op_on_partial_ord)] // JS `!(x > 0)`: NaN reads as not positive
pub(crate) fn solve_available_size(
    requested: f64,
    lot_step: f64,
    max_loss: f64,
    committed_before: f64,
    evaluate: &dyn Fn(f64) -> TradeModel,
) -> f64 {
    let size_of = |lots: f64| round_to_nearest_multiple_down(lots * lot_step, lot_step);
    let lots_of = |size: f64| math_round(round_to_nearest_multiple_down(size, lot_step) / lot_step);
    let fits_at = |lots: f64| {
        let model = evaluate(size_of(lots));
        model.unknown.is_none()
            && model.committed_loss.is_finite()
            && model.committed_loss <= model.max_loss + LOSS_EPSILON
    };
    let budget = max_loss - committed_before;
    let cost = evaluate(requested).committed_loss - committed_before;
    if !(cost > 0.0) {
        return 0.0;
    }
    // A zero raw budget can still fit whole lots within LOSS_EPSILON; only fitsAt decides.
    let seed = lots_of(math_min(
        requested,
        (requested * math_max(0.0, budget)) / cost,
    ));
    let mut lo = 0.0;
    let mut hi = lots_of(requested);
    // a seed that floors to no lots bounds nothing: the cap can still sit above it
    if seed > 0.0 {
        if fits_at(seed) {
            lo = seed;
        } else {
            hi = seed - 1.0;
        }
    }
    while lo < hi {
        let mid = ((lo + hi) / 2.0).ceil();
        if fits_at(mid) {
            lo = mid;
        } else {
            hi = mid - 1.0;
        }
    }
    if lo > 0.0 { size_of(lo) } else { 0.0 }
}

fn side_text(side: OrderSide) -> &'static str {
    match side {
        OrderSide::Buy => "buy",
        OrderSide::Sell => "sell",
    }
}

/// TS: describeEntry (`${side} ${nativeSize} at ${price}`).
pub(crate) fn describe_entry(entry: &UnknownBracketEntry) -> String {
    format!(
        "{} {} at {}",
        side_text(entry.side),
        js_number_string(entry.native_size),
        js_number_string(entry.price)
    )
}

/// TS: listed. "a", "a and b", "a, b and c".
pub(crate) fn listed(named: &[String]) -> String {
    match named {
        [one] => one.clone(),
        [] => " and undefined".to_string(),
        [head @ .., last] => format!("{} and {}", head.join(", "), last),
    }
}

/// TS: inFlight. A market send in flight, or a market row: a cancel cannot reach it.
pub(crate) fn in_flight(source: &EntrySource) -> bool {
    match source {
        EntrySource::Entry(entry) => entry.market_filled && entry.trigger.is_none(),
        EntrySource::Order(order) => order.order_type == OrderType::Market,
    }
}

/// TS: causeOrderId. The order a cause belongs to.
pub(crate) fn cause_order_id(book: &Book, cause: &BeyondCause) -> Option<String> {
    match &cause.source {
        EntrySource::Order(order) => Some(order.id.clone()),
        EntrySource::Entry(entry) => cause.named.order_id.clone().or_else(|| {
            book.reservation_of
                .as_ref()
                .and_then(|reservation_of| reservation_of(entry))
                .and_then(|reservation| reservation.order_id)
        }),
    }
}

/// TS: cancelling. A row whose cancel is in flight, or a reserved layer of that order.
pub(crate) fn cancelling(book: &Book, cause: &BeyondCause) -> bool {
    if let EntrySource::Order(order) = &cause.source {
        return order.status == OrderStatus::Canceling;
    }
    let Some(order_id) = cause_order_id(book, cause) else {
        return false;
    };
    book.orders
        .iter()
        .any(|order| order.id == order_id && order.status == OrderStatus::Canceling)
}

/// TS: checkedEntryStopAdd. The stop one tick past a resting row's fill the entry-stop gate admits as an add.
pub(crate) fn checked_entry_stop_add(
    book: &Book,
    side: PositionSide,
    entry: &UnknownBracketEntry,
) -> Option<f64> {
    // on `(book, book)` the strict path never admits an add to a stopless entry: only a proven replacement can
    if book.auto_stop_loss {
        return None;
    }
    book.entry_stop_replacement_of.as_ref()?;
    let tick = book.ctx.market.precision.price;
    let row = book.orders.iter().find(|order| {
        entry.order_id.as_ref() == Some(&order.id)
            && is_working_opening_order(order, entry_side_of(side), None)
    })?;
    if valid_price(row.stop_loss) || !valid_price(Some(tick)) {
        return None;
    }
    let to_stop = stop_tick_past_fill(fill_price_of(row, side), tick, side);
    let amend = EntryStopAmend {
        from_stop: None,
        to_stop: Some(to_stop),
        order_id: Some(row.id.clone()),
    };
    matches!(
        decide_entry_stop_amend(book, book, side, &amend),
        StopEditDecision::Allow(_)
    )
    .then_some(to_stop)
}

/// TS: unboundedTradeWarning. TS default: `checkAdds` false.
pub(crate) fn unbounded_trade_warning(
    model: &TradeModel,
    book: &Book,
    side: PositionSide,
    check_adds: bool,
    cancellable: Option<&dyn Fn(&UnknownBracketEntry) -> bool>,
) -> Option<Warning> {
    if model.committed_loss != f64::INFINITY || model.unknown.is_some() {
        return None;
    }
    let all = model.beyond_causes.as_deref().unwrap_or(&[]);
    let causes: Vec<&Rc<BeyondCause>> = all
        .iter()
        .enumerate()
        .filter(|(i, cause)| {
            all.iter()
                .position(|other| Rc::ptr_eq(&other.named, &cause.named))
                == Some(*i)
        })
        .map(|(_, cause)| cause)
        .collect();
    if causes.is_empty() {
        return None;
    }
    let fills: Vec<UnknownBracketEntry> = causes
        .iter()
        .filter(|cause| cause.named.filled)
        .map(|cause| (*cause.named).clone())
        .collect();
    // a reserved layer names its order, so a translated host can map it and see it beside its row
    let open: Vec<BeyondCause> = causes
        .iter()
        .filter(|cause| !cause.named.filled)
        .map(|cause| {
            let order_id = cause_order_id(book, cause);
            match order_id {
                Some(order_id) if cause.named.order_id.is_none() => BeyondCause {
                    named: Rc::new(UnknownBracketEntry {
                        order_id: Some(order_id),
                        ..(*cause.named).clone()
                    }),
                    ..(***cause).clone()
                },
                _ => (***cause).clone(),
            }
        })
        .collect();
    let pending: Vec<UnknownBracketEntry> = open
        .iter()
        .filter(|cause| in_flight(&cause.source))
        .map(|cause| UnknownBracketEntry {
            pending: true,
            ..(*cause.named).clone()
        })
        .collect();
    let leaving: Vec<UnknownBracketEntry> = open
        .iter()
        .filter(|cause| !in_flight(&cause.source) && cancelling(book, cause))
        .map(|cause| UnknownBracketEntry {
            cancelling: true,
            ..(*cause.named).clone()
        })
        .collect();
    let resting: Vec<UnknownBracketEntry> = open
        .iter()
        .filter(|cause| !in_flight(&cause.source) && !cancelling(book, cause))
        .map(|cause| {
            let add_stop_at = if check_adds && causes.len() == 1 {
                checked_entry_stop_add(book, side, &cause.named)
            } else {
                None
            };
            match add_stop_at {
                None => (*cause.named).clone(),
                Some(add_stop_at) => UnknownBracketEntry {
                    add_stop_at: Some(add_stop_at),
                    ..(*cause.named).clone()
                },
            }
        })
        .collect();
    let alone = resting.len() == causes.len();
    let lone_add = match resting.as_slice() {
        [only] if valid_price(only.add_stop_at) => only.add_stop_at,
        _ => None,
    };
    let add = lone_add.map_or(String::new(), |at| {
        format!(", or add a stop loss at {}", js_number_string(at))
    });
    // a resting entry the trader cannot cancel now (an anonymous reservation) leaves only a stop to offer (TEAL-540)
    let stuck =
        cancellable.is_some_and(|cancellable| resting.iter().any(|entry| !cancellable(entry)));
    let stop_only = match lone_add {
        Some(at) => format!(
            "To protect the trade, add a stop loss at {}.",
            js_number_string(at)
        ),
        None => {
            "To protect the trade, add a readable stop loss for the unprotected size.".to_string()
        }
    };
    let described = |entries: &[UnknownBracketEntry]| {
        listed(&entries.iter().map(describe_entry).collect::<Vec<_>>())
    };
    let auto = book.auto_stop_loss;
    let once_filled = plural(&resting, "it once it fills", "each one once it fills");
    let mut sentences: Vec<String> = Vec::new();
    if !resting.is_empty() {
        sentences.push(format!(
            "The resting {} {} may fill without a stop loss.",
            plural(&resting, "entry", "entries"),
            described(&resting)
        ));
    }
    if !pending.is_empty() {
        sentences.push(format!(
            "The market {} {} {} still pending and may fill without a stop loss; wait for {}.",
            plural(&pending, "order", "orders"),
            described(&pending),
            plural(&pending, "is", "are"),
            plural(&pending, "its outcome", "their outcomes")
        ));
    }
    if !leaving.is_empty() {
        sentences.push(format!(
            "The {} {} {} being cancelled and may fill before the {}.",
            plural(&leaving, "entry", "entries"),
            described(&leaving),
            plural(&leaving, "is", "are"),
            plural(
                &leaving,
                "cancel lands; wait for it",
                "cancels land; wait for them"
            )
        ));
    }
    if !fills.is_empty() {
        sentences.push(format!(
            "The {} {} may be left without a stop loss. {}",
            plural(&fills, "fill", "fills"),
            described(&fills),
            if auto {
                format!(
                    "Auto stop loss covers {} once the position updates.",
                    plural(&fills, "it", "them")
                )
            } else {
                "To protect the trade, add a readable stop loss for the unprotected size."
                    .to_string()
            }
        ));
    }
    if auto && !resting.is_empty() && stuck {
        sentences.push(format!("Auto stop loss covers {once_filled}."));
    }
    if !resting.is_empty() && !stuck {
        let what = if alone {
            plural(&resting, "it", "them").to_string()
        } else {
            format!("the resting {}", plural(&resting, "entry", "entries"))
        };
        sentences.push(if auto {
            format!("Cancel {what}, or wait: auto stop loss covers {once_filled}.")
        } else {
            format!(
                "{} {}{}.",
                if alone {
                    "To protect the trade, cancel"
                } else {
                    "Cancel"
                },
                what,
                add
            )
        });
    }
    if !auto && stuck && fills.is_empty() {
        sentences.push(stop_only);
    }
    let entries: Vec<UnknownBracketEntry> = resting
        .into_iter()
        .chain(pending)
        .chain(leaving)
        .chain(fills)
        .collect();
    let message = risk_message(
        MessageInfo::UnboundedTrade(UnboundedTradeParams {
            entries: entries.clone(),
            preceding: None,
            cancellable: stuck.then_some(Literal),
            auto_stop: auto.then_some(Literal),
        }),
        format!(
            "{}{}",
            if auto {
                ""
            } else {
                "The trade is still unbounded. "
            },
            sentences.join(" ")
        ),
    );
    Some(Warning {
        message: message.message,
        message_info: Some(message.message_info),
        entries,
    })
}

/// TS: namedEntriesText. `entries` are compared by position where TS uses `includes` (identity).
/// TS default: `cancel` true.
pub(crate) fn named_entries_text(
    entries: &[UnknownBracketEntry],
    why: &dyn Fn(bool) -> String,
    cancel: bool,
) -> String {
    let repairable =
        |entry: &UnknownBracketEntry| cancel && !entry.filled && valid_price(entry.add_stop_at);
    if entries.iter().any(repairable) {
        let mut parts: Vec<String> = entries
            .iter()
            .filter(|entry| repairable(entry))
            .map(|entry| {
                format!(
                    "The resting entry {} has no stop loss this app can read, {} Add a stop loss at {}, or cancel it.",
                    describe_entry(entry),
                    why(false),
                    js_number_string(entry.add_stop_at.unwrap_or(f64::NAN))
                )
            })
            .collect();
        let remaining: Vec<UnknownBracketEntry> = entries
            .iter()
            .filter(|entry| !repairable(entry))
            .cloned()
            .collect();
        if !remaining.is_empty() {
            parts.push(named_entries_text(&remaining, why, cancel));
        }
        return parts.join(" ");
    }
    let resting: Vec<String> = entries
        .iter()
        .filter(|entry| !entry.filled)
        .map(describe_entry)
        .collect();
    let fills: Vec<String> = entries
        .iter()
        .filter(|entry| entry.filled)
        .map(describe_entry)
        .collect();
    let mut parts: Vec<String> = Vec::new();
    if !resting.is_empty() {
        let one = resting.len() == 1;
        let cancel_text = if cancel {
            format!(" Cancel {}.", if one { "it" } else { "them" })
        } else {
            String::new()
        };
        parts.push(format!(
            "The resting {} {} {} no stop loss this app can read, {}{}",
            if one { "entry" } else { "entries" },
            listed(&resting),
            if one { "has" } else { "have" },
            why(resting.len() > 1),
            cancel_text
        ));
    }
    if !fills.is_empty() {
        let one = fills.len() == 1;
        parts.push(format!(
            "The {} {}, not in the position yet, {} no stop loss this app can read, {} Retry when the position updates.",
            if one { "fill" } else { "fills" },
            listed(&fills),
            if one { "has" } else { "have" },
            why(fills.len() > 1)
        ));
    }
    parts.join(" ")
}

fn unknown_why(plural: bool) -> String {
    format!(
        "so {} risk cannot be measured.",
        if plural { "their" } else { "its" }
    )
}

fn beyond_why(_: bool) -> String {
    "so an entry may fill after the trade has closed, with no stop to close it.".to_string()
}

/// TS: unknownBracketMessage. The `unknownBracket` text, naming each entry to cancel or wait out.
pub fn unknown_bracket_message(entries: Option<&[UnknownBracketEntry]>) -> String {
    match entries {
        Some(entries) if !entries.is_empty() => named_entries_text(entries, &unknown_why, true),
        _ => refusal_base_text(Refusal::UnknownBracket).to_string(),
    }
}

/// TS: beyondUnknownMessage. The `beyondLastStop` text when unread stops cause it.
pub fn beyond_unknown_message(entries: Option<&[UnknownBracketEntry]>) -> String {
    match entries {
        Some(entries) if !entries.is_empty() => named_entries_text(entries, &beyond_why, true),
        _ => refusal_base_text(Refusal::BeyondLastStop).to_string(),
    }
}

/// TS: refusalMessage (`reason: ModelUnknown | EnforcedRiskRefusal`; pass a `ModelUnknown` via `into()`).
/// `auto_stop_loss` is the book's: only the reasons `auto_stop_refusal_text` words read differently.
pub(crate) fn refusal_message(
    reason: Refusal,
    entries: Option<&[UnknownBracketEntry]>,
    auto_stop_loss: bool,
) -> Message {
    if let Some(text) = auto_stop_refusal_text(reason).filter(|_| auto_stop_loss) {
        return risk_message(
            MessageInfo::RiskReason(RiskReasonParams {
                reason,
                entries: None,
                auto_stop: Some(Literal),
            }),
            text.to_string(),
        );
    }
    let named = entries.filter(|entries| !entries.is_empty());
    let text = match reason {
        Refusal::UnknownBracket => unknown_bracket_message(entries),
        Refusal::BeyondLastStop => beyond_unknown_message(entries),
        _ => refusal_base_text(reason).to_string(),
    };
    risk_message(
        MessageInfo::RiskReason(RiskReasonParams {
            reason,
            entries: named.map(<[UnknownBracketEntry]>::to_vec),
            auto_stop: None,
        }),
        text,
    )
}

/// TS: refusalText.
pub(crate) fn refusal_text(
    reason: Refusal,
    entries: Option<&[UnknownBracketEntry]>,
    auto_stop_loss: bool,
) -> String {
    refusal_message(reason, entries, auto_stop_loss).message
}

/// TS: sizeText (`${Number(size.toPrecision(12))}`).
pub(crate) fn size_text(size: f64) -> String {
    js_number_string(number_from_string(
        &js_to_precision(size, 12.0).expect("precision is in 1..=100"),
    ))
}

/// TS: coveringWholeStop. A whole-position stop at the farthest stop the side already prices at.
pub(crate) fn covering_whole_stop(book: &Book, side: PositionSide) -> Option<Rc<Order>> {
    let position = side_position(book, side);
    let (AccountPolicy::Enforced(policy), Some(position)) = (&book.policy, position) else {
        return None;
    };
    let price = model_trade(book, side, policy, &position, &ModelOptions::default())
        .riding_bracket
        .filter(|price| valid_price(Some(*price)))?;
    let reference = book.reference_price.unwrap_or(f64::NAN);
    if if is_long(side) {
        price >= reference
    } else {
        price <= reference
    } {
        return None;
    }
    Some(Rc::new(Order {
        id: "enforced-risk:covering-stop".to_string(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: book.ctx.market.symbol.clone(),
        order_type: OrderType::StopLoss,
        side: if is_long(side) {
            OrderSide::Sell
        } else {
            OrderSide::Buy
        },
        price,
        amount: 0.0,
        filled: 0.0,
        remaining: 0.0,
        reduce_only: true,
        close: None,
        client_order_id: None,
        last_update: 0.0,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }))
}

/// TS: restingNeedsStopAdvice. What a `restingNeedsStop` refusal offers instead (TEAL-482). `None` where the gate admits
/// the market order with a stop the venue refuses on it (`entry_stop_refused`): the refusal then stands alone.
pub(crate) fn resting_needs_stop_advice(book: &Book, candidate: &Candidate) -> Option<Message> {
    let size = sum_sizes(&candidate.legs);
    let at_market = |on: &Book| {
        let market = Candidate {
            legs: vec![Leg {
                price: book.reference_price.unwrap_or(f64::NAN),
                native_size: size,
                market_filled: true,
                trigger: None,
            }],
            ..candidate.clone()
        };
        decide_with_bracket(on, &market, GateMode::Cap, false)
    };
    // of an admitted decision: undefined when all of it fits, else the part that does
    let fitting = |decision: &Decision| match decision {
        Decision::Cap(cap) => Some(size_text(cap.reducing_size + cap.available_size)),
        _ => None,
    };
    let market_result = at_market(book);
    let Decision::Refuse(market) = &market_result.decision else {
        if book
            .entry_stop_refused
            .is_some_and(|refused| refused.market)
            && valid_price(market_result.bracket_stop.flatten())
        {
            return None;
        }
        let fits = fitting(&market_result.decision);
        let text = match &fits {
            None => "Send it as a market order instead.".to_string(),
            Some(fits) => format!(
                "Send a market order of {fits} instead; that size fits within the max loss."
            ),
        };
        return Some(risk_message(
            MessageInfo::MarketAlternative(MarketAlternativeParams { size: fits }),
            text,
        ));
    };
    // under auto stop loss the trader is never offered a stop to add
    let stop = if market.reason == Refusal::NeedsAttachedStop && !book.auto_stop_loss {
        covering_whole_stop(book, side_of_order(candidate.side))
    } else {
        None
    };
    if let Some(stop) = stop {
        let mut orders = book.orders.clone();
        orders.push(stop.clone());
        let covered = at_market(&Book {
            orders,
            ..book.clone()
        })
        .decision;
        if !matches!(covered, Decision::Refuse(_)) {
            let fits = fitting(&covered);
            let send = match &fits {
                None => "it as a market order".to_string(),
                Some(fits) => format!("a market order of {fits}"),
            };
            return Some(risk_message(
                MessageInfo::MarketAlternativeWithStop(MarketAlternativeWithStopParams {
                    stop_price: stop.price,
                    size: fits,
                }),
                format!(
                    "A market order needs a stop loss for the whole position: add one at {}, then send {send}.",
                    js_number_string(stop.price)
                ),
            ));
        }
    }
    let why = match &market_result.refusal_advice {
        None => refusal_message(
            market.reason,
            market.unknown_bracket_entries.as_deref(),
            book.auto_stop_loss,
        ),
        Some(advice) => risk_message(
            MessageInfo::CheckedAdvice(CheckedAdviceParams::default()),
            advice.clone(),
        ),
    };
    Some(risk_message(
        MessageInfo::MarketAlternativeRefused(WhyParams {
            why: Box::new(why.message_info),
        }),
        format!("A market order would not be sent either. {}", why.message),
    ))
}

/// TS: openingRefusalMessage. `decision` is always `Cap` or `Refuse`. TS default: `holdsPosition` false.
pub(crate) fn opening_refusal_message(
    decision: &Decision,
    closing_denied: Option<ClosingDenied>,
    resting_advice: Option<&Message>,
    blocker_advice: Option<&Message>,
    checked_advice: Option<&str>,
    holds_position: bool,
    auto_stop_loss: bool,
) -> Message {
    let (reducing_size, refuse) = match decision {
        Decision::Cap(cap) => (cap.reducing_size, None),
        Decision::Refuse(refuse) => (refuse.reducing_size, Some(refuse)),
        _ => (0.0, None),
    };
    let standard = match (decision, refuse) {
        (Decision::Cap(cap), _) => risk_message(
            MessageInfo::OpeningSizeCap(AvailableSizeParams {
                available_size: cap.available_size,
            }),
            format!(
                "Only {} fits within the max loss.",
                js_number_string(cap.available_size)
            ),
        ),
        (_, Some(refuse)) => match (refuse.reason, blocker_advice, resting_advice) {
            (Refusal::BeyondLastStop, Some(blocker), _) => blocker.clone(),
            (Refusal::RestingNeedsStop, _, Some(resting)) => risk_message(
                MessageInfo::RestingOrderUnsupported(AdviceParams {
                    advice: Box::new(resting.message_info.clone()),
                    auto_stop: auto_stop_loss.then_some(Literal),
                }),
                format!(
                    "{} {}",
                    refusal_text(Refusal::RestingNeedsStop, None, auto_stop_loss),
                    resting.message
                ),
            ),
            _ => refusal_message(
                refuse.reason,
                refuse.unknown_bracket_entries.as_deref(),
                auto_stop_loss,
            ),
        },
        _ => refusal_message(Refusal::NoStop, None, auto_stop_loss),
    };
    let checked = match checked_advice {
        Some(advice) if advice != standard.message => {
            let params = match refuse {
                Some(refuse) => CheckedAdviceParams {
                    reason: Some(refuse.reason),
                    entries: refuse
                        .unknown_bracket_entries
                        .clone()
                        .filter(|entries| !entries.is_empty()),
                },
                None => CheckedAdviceParams::default(),
            };
            risk_message(MessageInfo::CheckedAdvice(params), advice.to_string())
        }
        _ => standard,
    };
    let warning = refuse.and_then(|refuse| refuse.warning.as_ref());
    let why = match warning {
        Some(warning) => {
            let cancellable = match &warning.message_info {
                Some(MessageInfo::UnboundedTrade(params)) => params.cancellable,
                _ => None,
            };
            risk_message(
                MessageInfo::UnboundedTrade(UnboundedTradeParams {
                    entries: warning.entries.clone(),
                    preceding: Some(Box::new(checked.message_info.clone())),
                    cancellable,
                    auto_stop: auto_stop_loss.then_some(Literal),
                }),
                format!("{} {}", checked.message, warning.message),
            )
        }
        None => checked.clone(),
    };
    let refused_with = |closing: OpeningClosing, text: String| {
        risk_message(
            MessageInfo::OpeningRefused(OpeningRefusedParams {
                closing,
                why: Box::new(why.message_info.clone()),
            }),
            text,
        )
    };
    // refuse mode sends no part of a flip; the close on its own is never refused (R3)
    if reducing_size > 0.0 {
        return refused_with(
            OpeningClosing::Flip,
            format!(
                "Not sent: this order would flip the position, and its opening part is refused. {} A reduce-only close of the existing position goes through.",
                why.message
            ),
        );
    }
    match closing_denied {
        Some(ClosingDenied::Taken) => {
            return refused_with(
                OpeningClosing::Taken,
                format!(
                    "Not sent: orders already working close the position first, so this order would open. {} A reduce-only close goes through.",
                    why.message
                ),
            );
        }
        Some(ClosingDenied::Resting) => {
            return refused_with(
                OpeningClosing::Resting,
                format!(
                    "Not sent: an order that rests and is not reduce-only opens if anything else closes the position first. {} A reduce-only order goes through.",
                    why.message
                ),
            );
        }
        Some(ClosingDenied::NoReduceOnly) => {
            return refused_with(
                OpeningClosing::NoReduceOnly,
                format!(
                    "Not sent: this market takes no reduce-only market order, so this order would open if anything else closes the position first. {} Closing the position goes through.",
                    why.message
                ),
            );
        }
        None => {}
    }
    // a side whose risk is all resting entries has nothing to reduce or close (TEAL-629)
    let reduce_still_works =
        holds_position && refuse.is_some_and(|refuse| refuse.reason == Refusal::OverRisked);
    let text = if checked.message == WAITING_FILL_TEXT || checked.message == WAITING_ORDER_TEXT {
        format!("Not sent: {}", why.message)
    } else {
        format!(
            "Not sent. {}{}",
            why.message,
            if reduce_still_works {
                format!(" {OVER_RISKED_WAY_OUT}")
            } else {
                String::new()
            }
        )
    };
    refused_with(OpeningClosing::None, text)
}

/// TS: checkedOpeningAdvice. Check an opening's proposed cancel against the whole gate.
/// `decision` is always `Cap` or `Refuse`.
pub(crate) fn checked_opening_advice(
    book: &Book,
    candidate: &Candidate,
    decision: &Decision,
) -> Option<CheckedAdvice> {
    let Decision::Refuse(decision) = decision else {
        return None;
    };
    if !matches!(
        decision.reason,
        Refusal::BeyondLastStop | Refusal::UnknownBracket
    ) {
        return None;
    }
    let side = side_of_order(candidate.side);
    let position = side_position(book, side);
    if position
        .as_ref()
        .is_some_and(|position| position.native_size == 0.0)
    {
        let extras = book.extra_entries.as_deref().unwrap_or(&[]);
        let waiting: Vec<_> = extras
            .iter()
            .filter(|entry| {
                entry.side == candidate.side
                    && !entry.close_only
                    && entry.native_size > 0.0
                    && entry.stop == Some(None)
            })
            .collect();
        if waiting.iter().any(|entry| entry.filled) {
            return Some(CheckedAdvice {
                message: WAITING_FILL_TEXT.to_string(),
                entries: None,
            });
        }
        if waiting
            .iter()
            .any(|entry| entry.market_filled && entry.trigger.is_none())
        {
            return Some(CheckedAdvice {
                message: WAITING_ORDER_TEXT.to_string(),
                entries: None,
            });
        }
    }
    let entries = decision.unknown_bracket_entries.as_deref().unwrap_or(&[]);
    let cause = |source: EntrySource, named: UnknownBracketEntry| {
        Rc::new(BeyondCause {
            stop: None,
            filled: false,
            bracket_unread: false,
            source,
            named: Rc::new(named),
        })
    };
    let mut sources: Vec<Rc<BeyondCause>> = book
        .orders
        .iter()
        .filter(|order| is_working_opening_order(order, candidate.side, book.leg_of.as_ref()))
        .map(|order| {
            cause(
                EntrySource::Order(order.clone()),
                UnknownBracketEntry {
                    order_id: Some(order.id.clone()),
                    side: order.side,
                    price: order.price,
                    native_size: (book.native_remaining)(order),
                    filled: false,
                    add_stop_at: None,
                    pending: false,
                    cancelling: false,
                },
            )
        })
        .collect();
    for entry in book.extra_entries.iter().flatten() {
        if entry.side != candidate.side || entry.close_only {
            continue;
        }
        let order_id = entry.id.clone().or_else(|| {
            book.reservation_of
                .as_ref()
                .and_then(|reservation_of| reservation_of(entry))
                .and_then(|reservation| reservation.order_id)
        });
        sources.push(cause(
            EntrySource::Entry(entry.clone()),
            UnknownBracketEntry {
                order_id,
                side: entry.side,
                price: entry.trigger.unwrap_or(entry.price),
                native_size: entry.native_size,
                filled: entry.filled,
                add_stop_at: None,
                pending: false,
                cancelling: false,
            },
        ));
    }
    let named: Vec<Rc<BeyondCause>> = sources
        .iter()
        .filter(|cause| entries.iter().any(|entry| same_entry(entry, &cause.named)))
        .cloned()
        .collect();
    let can_cancel = |cause: &BeyondCause| {
        cause.named.order_id.as_ref().is_some_and(|order_id| {
            may_rest(book, cause)
                && !book
                    .orders
                    .iter()
                    .any(|order| &order.id == order_id && order.status == OrderStatus::Canceling)
        })
    };
    let at = |cancelled: &[Rc<BeyondCause>]| {
        let resting: Vec<&Rc<BeyondCause>> =
            cancelled.iter().filter(|cause| can_cancel(cause)).collect();
        let ids: Vec<&String> = resting
            .iter()
            .filter_map(|cause| cause.named.order_id.as_ref())
            .collect();
        let removed: Vec<Rc<BeyondCause>> = sources
            .iter()
            .filter(|cause| {
                can_cancel(cause)
                    && (resting.iter().any(|other| Rc::ptr_eq(other, cause))
                        || cause
                            .named
                            .order_id
                            .as_ref()
                            .is_some_and(|id| ids.contains(&id)))
            })
            .cloned()
            .collect();
        // A cancelled remainder cannot erase possible fills, heard fills or market sends sharing its id.
        decide_with_bracket_only(
            &without_cancelled_remainders(book, &removed),
            candidate,
            GateMode::Cap,
            false,
        )
        .decision
    };
    let passes = |result: &Decision| matches!(result, Decision::Allow { .. } | Decision::Fits(_));
    let cleared = at(&named);
    if !entries.is_empty()
        && named
            .iter()
            .all(|cause| cause.named.filled || can_cancel(cause))
        && passes(&cleared)
    {
        let mut checked: Vec<UnknownBracketEntry> = cancellable_entries(book, side)
            .into_iter()
            .filter(|entry| {
                named
                    .iter()
                    .any(|cause| can_cancel(cause) && same_entry(entry, &cause.named))
            })
            .map(|entry| {
                match entries
                    .iter()
                    .find(|own| !own.filled && same_entry(own, &entry))
                {
                    Some(own) => UnknownBracketEntry {
                        order_id: entry.order_id.clone().or_else(|| own.order_id.clone()),
                        side: entry.side,
                        price: entry.price,
                        native_size: entry.native_size,
                        ..own.clone()
                    },
                    None => entry,
                }
            })
            .collect();
        checked.extend(entries.iter().filter(|entry| entry.filled).cloned());
        return Some(CheckedAdvice {
            message: refusal_text(decision.reason, Some(&checked), book.auto_stop_loss),
            entries: Some(checked),
        });
    }
    let cancellable: Vec<Rc<BeyondCause>> = sources
        .iter()
        .filter(|cause| can_cancel(cause))
        .cloned()
        .collect();
    if passes(&at(&cancellable)) {
        let trimmed = minimal_cancel(&cancellable, &[], &|excluded: &[EntrySource]| {
            let kept: Vec<Rc<BeyondCause>> = cancellable
                .iter()
                .filter(|cause| excluded.contains(&cause.source))
                .cloned()
                .collect();
            passes(&at(&kept))
        });
        let mut cancel: Vec<UnknownBracketEntry> = Vec::new();
        for cause in &trimmed {
            if !cancel.iter().any(|other| same_entry(&cause.named, other)) {
                cancel.push((*cause.named).clone());
            }
        }
        let described: Vec<String> = cancel.iter().map(describe_entry).collect();
        return Some(CheckedAdvice {
            message: format!(
                "Cancel the resting {} {}, then retry this order.",
                plural(&cancel, "entry", "entries"),
                listed(&described)
            ),
            entries: Some(cancel),
        });
    }
    if entries.is_empty() {
        return None;
    }
    let without_all = decide_with_bracket_only(
        &without_entries(book, &sources),
        candidate,
        GateMode::Cap,
        false,
    )
    .decision;
    let own = match &without_all {
        Decision::Cap(cap) => format!(
            "Only {} fits within the max loss.",
            js_number_string(cap.available_size)
        ),
        Decision::Refuse(refuse) => refusal_text(refuse.reason, None, book.auto_stop_loss),
        _ => String::new(),
    };
    let unknown = decision.reason == Refusal::UnknownBracket;
    let why = move |plural: bool| {
        if unknown {
            unknown_why(plural)
        } else {
            beyond_why(plural)
        }
    };
    let cause_text = named_entries_text(entries, &why, false);
    let pending = if named
        .iter()
        .any(|cause| !cause.named.filled && !can_cancel(cause))
    {
        " An order update is pending; retry once it arrives."
    } else {
        ""
    };
    Some(CheckedAdvice {
        message: format!("{own} {cause_text}{pending}").trim().to_string(),
        entries: None,
    })
}

/// TS: closingDeniedOf. Why a one-way order gets less closing credit than the position offers.
pub(crate) fn closing_denied_of(
    book: &Book,
    candidate: &Candidate,
    reducing_size: f64,
) -> Option<ClosingDenied> {
    let as_market = Candidate {
        legs: candidate
            .legs
            .iter()
            .map(|leg| Leg {
                market_filled: true,
                trigger: None,
                ..leg.clone()
            })
            .collect(),
        ..candidate.clone()
    };
    let offered = classify_exposure(
        &as_market,
        &book.positions,
        &book.ctx.market,
        &ClassifyOptions {
            pending_closes: None,
            reduce_only_market: Some(true),
        },
    );
    if offered.reducing_size <= reducing_size {
        return None;
    }
    if !executes_at_once(candidate) {
        return Some(ClosingDenied::Resting);
    }
    Some(if book.reduce_only_market {
        ClosingDenied::Taken
    } else {
        ClosingDenied::NoReduceOnly
    })
}

/// TS: reducingReserve (`{}` is `None`, `{ reserve: 'close' }` is `Some(Close)`).
pub(crate) fn reducing_reserve(
    book: &Book,
    candidate: &Candidate,
    credited: bool,
) -> Option<SendReserve> {
    if is_hedged(&book.positions) {
        return None;
    }
    if credited {
        return Some(SendReserve::Close);
    }
    // a resting reduce-only order executes only once price reaches it, like any stop or take profit
    let reference = book.reference_price;
    let at_once = |leg: &Leg| {
        leg.trigger.is_none()
            && (leg.market_filled
                || !valid_price(reference)
                || match (candidate.side, reference) {
                    (OrderSide::Buy, Some(reference)) => leg.price >= reference,
                    (OrderSide::Sell, Some(reference)) => leg.price <= reference,
                    _ => false,
                })
    };
    candidate
        .legs
        .iter()
        .all(at_once)
        .then_some(SendReserve::Close)
}

/// TS: sendsOf. `bracket_stop` is `number | null | undefined`.
pub(crate) fn sends_of(
    book: &Book,
    candidate: &Candidate,
    decision: &Decision,
    opening: f64,
    bracket_stop: Option<Option<f64>>,
) -> Vec<OrderSend> {
    let total = sum_sizes(&candidate.legs);
    let closing = candidate.reduce_only == Some(true) || candidate.closes_position == Some(true);
    if let Decision::Allow { why } = decision
        && *why != AllowWhy::Reducing
    {
        return vec![OrderSend {
            native_size: total,
            reduce_only: closing,
            reserve: None,
            bracket_stop: None,
        }];
    }
    if closing {
        return vec![OrderSend {
            native_size: total,
            reduce_only: true,
            reserve: reducing_reserve(book, candidate, false),
            bracket_stop: None,
        }];
    }
    let hedged = is_hedged(&book.positions);
    let closes_leg = candidate
        .position_side
        .is_some_and(|leg| leg != side_of_order(candidate.side));
    // hedge mode: on the leg it closes it cannot open the other one, so it goes as it is
    if hedged && closes_leg {
        return vec![OrderSend {
            native_size: total,
            reduce_only: false,
            reserve: None,
            bracket_stop: None,
        }];
    }
    let reducing = match decision {
        Decision::Allow { .. } => total,
        Decision::Fits(fits) => fits.reducing_size,
        Decision::Cap(cap) => cap.reducing_size,
        Decision::Refuse(refuse) => refuse.reducing_size,
    };
    let mut sends = Vec::new();
    if reducing > 0.0 {
        sends.push(OrderSend {
            native_size: reducing,
            reduce_only: true,
            reserve: reducing_reserve(book, candidate, true),
            bracket_stop: None,
        });
    }
    if opening > 0.0 {
        let bracket_stop = match bracket_stop {
            Some(None) => Some(None),
            Some(Some(stop)) if valid_price(Some(stop)) => Some(Some(stop)),
            _ => None,
        };
        sends.push(OrderSend {
            native_size: opening,
            reduce_only: false,
            reserve: Some(SendReserve::Send),
            bracket_stop,
        });
    }
    sends
}

/// TS: openingBlockerAdvice. Flat-book blockers, independent of the verified cancellation list.
pub(crate) fn opening_blocker_advice(
    book: &Book,
    candidate: &Candidate,
    mode: GateMode,
    has_cancellation_metadata: bool,
) -> Option<BlockerAdvice> {
    let AccountPolicy::Enforced(policy) = &book.policy else {
        return None;
    };
    let side = side_of_order(candidate.side);
    let position = side_position(book, side)?;
    if position.native_size > 0.0 {
        return None;
    }
    let mut model = model_trade(book, side, policy, &position, &ModelOptions::default());
    if model.stop_state == StopState::None
        && valid_price(candidate.attached_stop)
        && model.unknown.is_none()
        && !model.committed_loss.is_finite()
    {
        model = model_trade(
            book,
            side,
            policy,
            &position,
            &ModelOptions {
                attached_stop: candidate.attached_stop,
                ..ModelOptions::default()
            },
        );
    }
    let blockers: Vec<Rc<BeyondCause>> = model
        .beyond_causes
        .iter()
        .flatten()
        .filter(|cause| {
            !cause.filled
                && (cause.bracket_unread
                    || match cause.stop {
                        Some(None) => false,
                        Some(Some(stop)) => !valid_price(Some(stop)),
                        None => true,
                    })
        })
        .cloned()
        .collect();
    let unread_blockers = |entries: Vec<UnknownBracketEntry>| {
        let described: Vec<String> = entries.iter().map(describe_entry).collect();
        let text = format!(
            "{} Blocking entries with no readable stop loss: {}.",
            refusal_base_text(Refusal::BeyondLastStop),
            listed(&described)
        );
        risk_message(
            MessageInfo::OpeningUnreadBlockers(EntriesParams { entries }),
            text,
        )
    };
    if blockers.is_empty() {
        let entries = model.beyond_unknown_entries.clone();
        let some_resting = entries
            .as_ref()
            .is_some_and(|entries| entries.iter().any(|entry| !entry.filled));
        if has_cancellation_metadata || !some_resting {
            return None;
        }
        return Some(BlockerAdvice {
            message: unread_blockers(entries.unwrap_or_default()),
            cancel: None,
            repair: false,
        });
    }
    let admits = |projected: &Book| {
        can_send_opening(
            &decide_with_bracket_only(projected, candidate, mode, false).decision,
            mode,
        )
    };
    let cancellable = cancellable_entries(book, side);
    // Only an order the trader can name: an anonymous reservation has nothing to cancel yet (review K).
    let to_cancel: Vec<Rc<BeyondCause>> = blockers
        .iter()
        .filter(|cause| {
            cause.named.order_id.is_some()
                && may_rest(book, cause)
                && cancellable
                    .iter()
                    .any(|entry| same_entry(entry, &cause.named))
        })
        .cloned()
        .collect();
    let named: Vec<UnknownBracketEntry> = to_cancel
        .iter()
        .map(|cause| (*cause.named).clone())
        .collect();
    let stops = if book.entry_stop_replacement_of.is_some() {
        entry_stop_advice(book, side, &named, candidate)
    } else {
        named.clone()
    };
    let repairs: Vec<UnknownBracketEntry> = stops
        .into_iter()
        .map(|entry| {
            let Some(add_stop_at) = entry.add_stop_at.filter(|at| valid_price(Some(*at))) else {
                return entry;
            };
            let amend = EntryStopAmend {
                from_stop: None,
                to_stop: Some(add_stop_at),
                order_id: entry.order_id.clone(),
            };
            let projected = project_entry_stop_replacement(book, book, side, &amend);
            if projected.as_ref().is_some_and(admits) {
                return entry;
            }
            UnknownBracketEntry {
                add_stop_at: None,
                ..entry
            }
        })
        .collect();
    if !to_cancel.is_empty() {
        let projected = without_cancelled_remainders(book, &to_cancel);
        if admits(&projected) {
            let cancel = if book.auto_stop_loss { named } else { repairs };
            return Some(BlockerAdvice {
                message: refusal_message(
                    Refusal::BeyondLastStop,
                    Some(&cancel),
                    book.auto_stop_loss,
                ),
                cancel: Some(cancel),
                repair: false,
            });
        }
    }
    let repair = repairs.iter().find(|entry| valid_price(entry.add_stop_at));
    if let Some(repair) = repair.filter(|_| !book.auto_stop_loss) {
        let stop_price = repair.add_stop_at.unwrap_or(f64::NAN);
        return Some(BlockerAdvice {
            message: risk_message(
                MessageInfo::OpeningEntryStopRepair(EntryStopRepairParams {
                    entry: repair.clone(),
                    stop_price,
                }),
                format!(
                    "The entry {} has no stop loss this app can read. Add a stop loss at {} to it.",
                    describe_entry(repair),
                    js_number_string(stop_price)
                ),
            ),
            cancel: None,
            repair: true,
        });
    }
    Some(BlockerAdvice {
        message: unread_blockers(
            blockers
                .iter()
                .map(|cause| (*cause.named).clone())
                .collect(),
        ),
        cancel: None,
        repair: repair.is_some(),
    })
}

/// TS: enforceOpeningRisk. What to send for an opening order: all of it, the part that fits, or nothing.
pub fn enforce_opening_risk(book: &Book, candidate: &Candidate, mode: GateMode) -> Outcome {
    let result = decide_with_bracket(book, candidate, mode, true);
    let decision = &result.decision;
    let sent = |opening: f64, capped: bool| {
        let sends = sends_of(book, candidate, decision, opening, result.bracket_stop);
        Outcome::Sent(SentOutcome {
            send: Literal,
            native_size: sends
                .iter()
                .fold(0.0, |total, part| total + part.native_size),
            capped,
            decision: decision.clone(),
            sends,
        })
    };
    let (reducing_size, opening) = match decision {
        Decision::Allow { .. } => return sent(0.0, false),
        Decision::Fits(fits) => return sent(fits.opening_size, false),
        Decision::Cap(cap) => (cap.reducing_size, cap.available_size),
        Decision::Refuse(refuse) => (refuse.reducing_size, 0.0),
    };
    let not_sent = || {
        let resting_advice = match decision {
            Decision::Refuse(refuse) if refuse.reason == Refusal::RestingNeedsStop => {
                resting_needs_stop_advice(book, candidate)
            }
            _ => None,
        };
        let opening_side = classify_exposure(
            candidate,
            &book.positions,
            &book.ctx.market,
            &ClassifyOptions::default(),
        )
        .opening_side;
        let message = opening_refusal_message(
            decision,
            closing_denied_of(book, candidate, reducing_size),
            resting_advice.as_ref(),
            result.blocker_advice.as_ref(),
            result.refusal_advice.as_deref(),
            holds_position_on(book, opening_side),
            book.auto_stop_loss,
        );
        Outcome::NotSent(NotSentOutcome {
            send: Literal,
            decision: decision.clone(),
            message: message.message,
            message_info: Some(message.message_info),
        })
    };
    if mode == GateMode::Refuse {
        return not_sent();
    }
    if reducing_size + opening > 0.0 {
        sent(opening, true)
    } else {
        not_sent()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::messages::{auto_covering_rest, auto_no_stop_yet, auto_resting_unsupported};

    const REWORDED: [Refusal; 4] = [
        Refusal::NoStop,
        Refusal::NotFullyStopped,
        Refusal::NeedsAttachedStop,
        Refusal::RestingNeedsStop,
    ];

    #[test]
    fn auto_stop_texts_never_ask_for_a_stop() {
        for reason in REWORDED {
            let text = auto_stop_refusal_text(reason).expect("reworded");
            for sentence in text.to_lowercase().split(['.', ';', ':']) {
                let words: Vec<&str> = sentence
                    .split(|c: char| !c.is_alphanumeric())
                    .filter(|word| !word.is_empty())
                    .collect();
                let asks = words
                    .iter()
                    .position(|word| ["add", "place", "set", "need", "needs"].contains(word))
                    .is_some_and(|at| words[at..].contains(&"stop"));
                assert!(!asks, "{reason:?}: {text}");
            }
        }
    }

    /// The host says the same thing of the same state, so the sentence naming it must not drift from the host's.
    #[test]
    fn auto_stop_texts_open_with_the_host_sentence() {
        for (reason, host) in [
            (Refusal::NoStop, auto_no_stop_yet()),
            (Refusal::NotFullyStopped, auto_covering_rest()),
            (Refusal::RestingNeedsStop, auto_resting_unsupported()),
        ] {
            let text = auto_stop_refusal_text(reason).expect("reworded");
            let state = text.split_inclusive('.').next().expect("a sentence");
            assert!(
                host.text.starts_with(&format!("Not sent. {state}")),
                "{reason:?}: {text} / {}",
                host.text
            );
        }
    }
}
