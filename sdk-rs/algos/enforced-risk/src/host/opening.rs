//! TS: enforcedRiskOpening.ts (`decideEnforcedRiskOpening`), and pastMaxLossAlone from
//! enforcedRiskAutoStopExclusion.ts. The read-only admission an opening order is sent or previewed on.

use std::rc::Rc;

use safe_cex_num::{js_number_string, math_max, math_min};

use super::messages::{self, RuntimeMessage};
use super::state::{AutoStopState, HostPosition};
use crate::core::auto_stop::auto_stop_add_floor;
use crate::core::budget::first_tick_past;
use crate::core::exposure::valid_price;
use crate::types::{
    AutoStopNoneReason, AutoStopOpening, AutoStopOpeningAt, AutoStopOpeningOptions,
    AutoStopOptions, AutoStopOrRefused, Book, Candidate, CandidateHead, Decision, GateMode, Leg,
    Literal, NotSentOutcome, OrderSide, Outcome, PositionSide, Refusal,
};
use crate::{auto_stop_book, auto_stop_opening, auto_stop_price, enforce_opening_risk};

/// TS: AutoStopRefusalReason. The core's `none` reasons, and `stopLimit` (SDK TEAL-614).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AutoStopRefusalReason {
    NotEnforced,
    Flat,
    Unknown,
    PastMaxLoss,
    NoFit,
    Liquidation,
    StopLimit,
}

impl From<AutoStopNoneReason> for AutoStopRefusalReason {
    fn from(reason: AutoStopNoneReason) -> Self {
        match reason {
            AutoStopNoneReason::NotEnforced => AutoStopRefusalReason::NotEnforced,
            AutoStopNoneReason::Flat => AutoStopRefusalReason::Flat,
            AutoStopNoneReason::Unknown => AutoStopRefusalReason::Unknown,
            AutoStopNoneReason::PastMaxLoss => AutoStopRefusalReason::PastMaxLoss,
            AutoStopNoneReason::NoFit => AutoStopRefusalReason::NoFit,
            AutoStopNoneReason::Liquidation => AutoStopRefusalReason::Liquidation,
        }
    }
}

/// TS: AUTO_STOP_REFUSALS.
pub fn auto_stop_refusal(
    reason: AutoStopRefusalReason,
    symbol: &str,
    side: PositionSide,
) -> RuntimeMessage {
    match reason {
        AutoStopRefusalReason::NotEnforced => messages::auto_market(),
        AutoStopRefusalReason::Flat => messages::auto_flat(),
        AutoStopRefusalReason::Unknown => messages::auto_data(),
        AutoStopRefusalReason::PastMaxLoss => messages::auto_past_max_loss(),
        AutoStopRefusalReason::NoFit => messages::auto_no_fit(),
        AutoStopRefusalReason::Liquidation => messages::auto_liquidation(),
        AutoStopRefusalReason::StopLimit => {
            messages::not_sent(messages::auto_stop_limit_cancel(symbol, side))
        }
    }
}

fn order_side_text(side: OrderSide) -> &'static str {
    match side {
        OrderSide::Buy => "buy",
        OrderSide::Sell => "sell",
    }
}

/// TS: autoStopWorded. A core refusal that reads "this trade has no stop" says auto stop loss has
/// not covered it yet (TEAL-615).
pub fn auto_stop_worded(outcome: Outcome) -> Outcome {
    match auto_stop_wording(&outcome) {
        None => outcome,
        Some(message) => worded_with(outcome, &message),
    }
}

fn worded_with(outcome: Outcome, message: &RuntimeMessage) -> Outcome {
    let Outcome::NotSent(not_sent) = outcome else {
        return outcome;
    };
    Outcome::NotSent(NotSentOutcome {
        send: Literal,
        decision: not_sent.decision,
        message: message.text.clone(),
        message_info: None,
    })
}

/// The runtime message [`auto_stop_worded`] words `outcome` with, if it rewords it.
pub fn auto_stop_wording(outcome: &Outcome) -> Option<RuntimeMessage> {
    let Outcome::NotSent(not_sent) = outcome else {
        return None;
    };
    let Decision::Refuse(decision) = &not_sent.decision else {
        return None;
    };
    match decision.reason {
        Refusal::NoStop => Some(messages::auto_no_stop_yet()),
        Refusal::NotFullyStopped => Some(messages::auto_covering_rest()),
        Refusal::RestingNeedsStop => Some(messages::auto_resting_unsupported()),
        _ => decision
            .warning
            .as_ref()
            .filter(|warning| !warning.entries.is_empty())
            .map(|warning| {
                let entries: Vec<String> = warning
                    .entries
                    .iter()
                    .map(|entry| {
                        format!(
                            "{} {} at {}",
                            order_side_text(entry.side),
                            js_number_string(entry.native_size),
                            js_number_string(entry.price)
                        )
                    })
                    .collect();
                messages::auto_unstopped_entries(&entries.join(", "))
            }),
    }
}

/// TS: tightenedBook. The core's tightened book with the trader's own stops put back where they rest.
pub fn tightened_book(
    state: &AutoStopState,
    book: &Book,
    account: &str,
    side: PositionSide,
    price: f64,
    now: f64,
) -> Book {
    let mut tightened = auto_stop_book(book, side, price);
    tightened.orders = tightened
        .orders
        .iter()
        .enumerate()
        .map(|(i, order)| match book.orders.get(i) {
            Some(before)
                if !Rc::ptr_eq(order, before)
                    && !state.owns_auto_stop(before, &book.orders, account, now) =>
            {
                Rc::clone(before)
            }
            _ => Rc::clone(order),
        })
        .collect();
    tightened
}

/// TS: EnforcedRiskOpeningOptions.
#[derive(Clone, Copy, Debug)]
pub struct OpeningOptions<'a> {
    /// TS default false.
    pub preview: bool,
    pub account: &'a str,
    pub exchange_name: Option<&'a str>,
}

/// What `decideEnforcedRiskOpening` answers.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)] // one TS result shape per variant, built once per decision
pub enum OpeningDecision {
    Refuse {
        reason: AutoStopRefusalReason,
        message: RuntimeMessage,
    },
    Decision {
        outcome: Outcome,
        /// Wording for a refusal or an Auto SL distance cap.
        worded: Option<RuntimeMessage>,
        candidate: Candidate,
        auto_stop: Option<AutoStopOpeningAt>,
        auto_sized: bool,
    },
}

/// TS: decideEnforcedRiskOpening. TS default: `autoStopLoss` false. `positions` are the book's
/// rows with their liquidation price, which the crate's `Position` does not carry; `now` is the
/// clock `ownsAutoStop` reads.
#[allow(clippy::too_many_arguments)]
pub fn decide_enforced_risk_opening(
    state: &AutoStopState,
    book: &Book,
    candidate: &Candidate,
    mode: GateMode,
    auto_stop_loss: bool,
    options: OpeningOptions<'_>,
    positions: &[HostPosition],
    now: f64,
) -> OpeningDecision {
    let OpeningOptions {
        preview,
        account,
        exchange_name,
    } = options;
    let side = match candidate.side {
        OrderSide::Buy => PositionSide::Long,
        OrderSide::Sell => PositionSide::Short,
    };
    let symbol = book.ctx.market.symbol.as_str();
    let mut auto_stop: Option<AutoStopOpeningAt> = None;
    let mut refused_at: Option<f64> = None;
    // the add floor the core named on its refusal (TEAL-844): the floor's only if the gate refuses
    let mut refused_floor: Option<f64> = None;
    if auto_stop_loss
        && candidate.reduce_only != Some(true)
        && candidate.closes_position != Some(true)
    {
        let core_book = state.core_book_of(book, account, symbol, side, exchange_name, now);
        let owned = state.auto_stop_options_of(account, &book.orders, positions, symbol, side, now);
        let opening_options = AutoStopOpeningOptions {
            stop_order_id: owned.stop_order_id,
            candidate: Some(CandidateHead {
                side: candidate.side,
                reduce_only: candidate.reduce_only,
                closes_position: candidate.closes_position,
                position_side: candidate.position_side,
            }),
            liquidation_price: owned.liquidation_price,
            liquidation_buffer_bps: owned.liquidation_buffer_bps,
            owns_stop: owned.owns_stop,
            owns_entry_bracket: owned.owns_entry_bracket,
        };
        match auto_stop_opening(&core_book, side, &candidate.legs, &opening_options) {
            AutoStopOpening::Price(at) => auto_stop = Some(at),
            AutoStopOpening::Refused(refused) => {
                refused_at = Some(refused.price);
                refused_floor = refused.min_stop_distance_percent;
            }
            // with legs, `flat` is an order that only closes: the gate decides it as it is
            AutoStopOpening::None(none)
                if none.reason == AutoStopNoneReason::Flat && !candidate.legs.is_empty() => {}
            AutoStopOpening::None(none) => {
                let reason = AutoStopRefusalReason::from(none.reason);
                // a `noFit` the minimum stop distance alone caused names it (TEAL-844), where the
                // smallest add fits nearer on the real book too (Codex review of #4414, CX-F4)
                let message = match none.min_stop_distance_percent {
                    Some(percent)
                        if reason == AutoStopRefusalReason::NoFit
                            && smallest_fits_nearer(state, book, candidate, side, account, now) =>
                    {
                        messages::auto_no_fit_distance(percent)
                    }
                    _ => auto_stop_refusal(reason, symbol, side),
                };
                return OpeningDecision::Refuse { reason, message };
            }
        }
    }
    let stop_at = auto_stop.as_ref().map(|at| at.price).or(refused_at);
    let decision_book = match stop_at {
        Some(stop_at) if preview || refused_at.is_some() => {
            tightened_book(state, book, account, side, stop_at, now)
        }
        _ => book.clone(),
    };
    let mut admitted = candidate.clone();
    if let Some(at) = &auto_stop {
        admitted.legs = at.legs.clone();
    }
    if stop_at.is_some() {
        admitted.attached_stop = stop_at;
    }
    let decided = enforce_opening_risk(&decision_book, &admitted, mode);
    // Codex review of #4414: the core named the floor on its own book; it is the floor's only where
    // the smallest add fits nearer than it on the real book, the trader's stops back
    let refused_floor = refused_floor.filter(|_| {
        matches!(decided, Outcome::NotSent(_))
            && smallest_fits_nearer(state, book, &admitted, side, account, now)
    });
    let worded = match &decided {
        Outcome::Sent(sent) => auto_stop
            .as_ref()
            .and_then(|at| at.min_stop_distance_percent)
            .or_else(|| {
                let (floor, percent) = auto_stop_add_floor(book, side)?;
                (refused_at == Some(floor)
                    && sent.capped
                    && sent.sends.iter().any(|send| !send.reduce_only))
                .then_some(percent)
            })
            .map(messages::auto_stop_distance_cap),
        Outcome::NotSent(_) if auto_stop_loss => refused_wording(&decided, refused_floor),
        Outcome::NotSent(_) => None,
    };
    let outcome = match &worded {
        Some(message) => worded_with(decided, message),
        None => decided,
    };
    let auto_sized = auto_stop
        .as_ref()
        .is_some_and(|at| at.sent_size < at.requested_size * (1.0 - 1e-9));
    OpeningDecision::Decision {
        outcome,
        worded,
        candidate: admitted,
        auto_stop,
        auto_sized,
    }
}

/// Whether one lot of each of `candidate`'s legs is admitted on the real book (the trader's stops
/// back) with its stop at the nearest tick past the market and its own legs. Entries resting
/// deeper are not looked at: a stop they would strand refuses, which keeps the gate's own wording.
fn smallest_fits_nearer(
    state: &AutoStopState,
    book: &Book,
    candidate: &Candidate,
    side: PositionSide,
    account: &str,
    now: f64,
) -> bool {
    let tick = book.ctx.market.precision.price;
    let (Some(lot_step), Some(reference)) = (book.lot_step, book.reference_price) else {
        return false;
    };
    if !valid_price(Some(lot_step)) || !valid_price(Some(reference)) || !valid_price(Some(tick)) {
        return false;
    }
    let is_long = side == PositionSide::Long;
    let deepest = candidate
        .legs
        .iter()
        .flat_map(|leg| std::iter::once(leg.price).chain(leg.trigger))
        .fold(reference, |deep, price| {
            if is_long {
                math_min(deep, price)
            } else {
                math_max(deep, price)
            }
        });
    let nearest = first_tick_past(deepest, tick, is_long);
    if !valid_price(Some(nearest)) {
        return false;
    }
    let smallest = Candidate {
        legs: candidate
            .legs
            .iter()
            .map(|leg| Leg {
                native_size: math_min(leg.native_size, lot_step),
                ..leg.clone()
            })
            .collect(),
        attached_stop: Some(nearest),
        ..candidate.clone()
    };
    matches!(
        enforce_opening_risk(
            &tightened_book(state, book, account, side, nearest, now),
            &smallest,
            GateMode::Refuse,
        ),
        Outcome::Sent(_)
    )
}

/// Auto stop loss's wording for an order not sent. A refusal at the add floor the core named is the
/// floor's (TEAL-844) only where the gate refuses there over the max loss, and after
/// `auto_stop_wording`'s own reasons. The gate decides on the real book, the trader's stops back,
/// so any other refusal (a stop past the market, an unread bracket) and a refuse-mode cap, which
/// found a size that fits, keep the gate's message.
pub(crate) fn refused_wording(
    outcome: &Outcome,
    refused_floor: Option<f64>,
) -> Option<RuntimeMessage> {
    auto_stop_wording(outcome).or_else(|| match (outcome, refused_floor) {
        (Outcome::NotSent(not_sent), Some(percent))
            if matches!(
                &not_sent.decision,
                Decision::Refuse(refuse)
                    if matches!(refuse.reason, Refusal::OverRisked | Refusal::ExceedsMaxLoss)
            ) =>
        {
            Some(messages::auto_no_fit_distance(percent))
        }
        _ => None,
    })
}

/// TS: pastMaxLossAlone. The position alone, without its entries and stops, is past its max loss
/// (TEAL-600); `noFit` reads the same for a core from before TEAL-608.
pub fn past_max_loss_alone(book: &Book, side: PositionSide) -> bool {
    let mut alone = book.clone();
    alone.orders = Vec::new();
    alone.extra_entries = Some(Vec::new());
    matches!(
        auto_stop_price(&alone, side, &AutoStopOptions::default()),
        AutoStopOrRefused::None(none)
            if matches!(none.reason, AutoStopNoneReason::PastMaxLoss | AutoStopNoneReason::NoFit)
    )
}

#[cfg(test)]
#[path = "opening_tests.rs"]
mod tests;
