//! TS: enforcedRiskOpening.ts (`decideEnforcedRiskOpening`), and pastMaxLossAlone from
//! enforcedRiskAutoStopExclusion.ts. The read-only admission an opening order is sent or previewed on.

use std::rc::Rc;

use safe_cex_num::js_number_string;

use super::messages::{self, RuntimeMessage};
use super::state::{AutoStopState, HostPosition};
use crate::attached_legs::is_working_opening_row;
use crate::types::{
    AutoStopBlock, AutoStopBlockKind, AutoStopNoneReason, AutoStopOpening, AutoStopOpeningAt,
    AutoStopOpeningOptions, AutoStopOptions, AutoStopOrRefused, Book, BracketEntry, Candidate,
    CandidateHead, Decision, GateMode, Literal, NotSentOutcome, Order, OrderHook, OrderSide,
    Outcome, OwnsEntryBracket, PositionSide, Refusal,
};
use crate::{auto_stop_book, auto_stop_opening, auto_stop_price, enforce_opening_risk};

/// TS: AutoStopRefusalReason. The core's `none` reasons, and `stopLimit` (SDK TEAL-614).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

/// TS: AUTO_STOP_REFUSALS. `blocked_by` names what keeps the stop from sitting nearer (TEAL-736).
pub fn auto_stop_refusal(
    reason: AutoStopRefusalReason,
    symbol: &str,
    side: PositionSide,
    blocked_by: Option<&AutoStopBlock>,
) -> RuntimeMessage {
    let blocked = |kind: AutoStopBlockKind| {
        blocked_by
            .filter(|block| block.kind == kind)
            .map(|block| block.price)
    };
    match reason {
        AutoStopRefusalReason::NotEnforced => messages::auto_market(),
        AutoStopRefusalReason::Flat => messages::auto_flat(),
        AutoStopRefusalReason::Unknown => messages::auto_data(),
        // past the market the general sentence is the reason: the trade itself already uses all of its max loss
        AutoStopRefusalReason::PastMaxLoss => match blocked(AutoStopBlockKind::Entry) {
            Some(price) => messages::auto_past_max_loss_past_entry(price),
            None => messages::auto_past_max_loss(),
        },
        AutoStopRefusalReason::NoFit => match (
            blocked(AutoStopBlockKind::Entry),
            blocked(AutoStopBlockKind::Market),
        ) {
            (Some(price), _) => messages::auto_no_fit_past_entry(price),
            (None, Some(price)) => messages::auto_no_fit_at_market(price),
            (None, None) => messages::auto_no_fit(),
        },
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

fn entry_side_of(side: PositionSide) -> OrderSide {
    match side {
        PositionSide::Long => OrderSide::Buy,
        PositionSide::Short => OrderSide::Sell,
    }
}

/// `autoStopOptionsOf`'s `ownsEntryBracket`, which reads no position.
fn owns_entry_bracket_of(
    state: &AutoStopState,
    book: &Book,
    account: &str,
    side: PositionSide,
    now: f64,
) -> Option<OwnsEntryBracket> {
    state
        .auto_stop_options_of(
            account,
            &book.orders,
            &[],
            &book.ctx.market.symbol,
            side,
            now,
        )
        .owns_entry_bracket
}

/// TS: tightenedBook. The core's tightened book with the trader's own stops and entry brackets put
/// back where they rest. An entry is judged as an entry (TEAL-736): one recorded but untagged is
/// auto stop loss's though no stop rule names it.
pub fn tightened_book(
    state: &AutoStopState,
    book: &Book,
    account: &str,
    side: PositionSide,
    price: f64,
    now: f64,
) -> Book {
    let mut tightened = auto_stop_book(book, side, price, None);
    let entry_side = entry_side_of(side);
    let owns_entry_bracket = owns_entry_bracket_of(state, book, account, side, now);
    let owns = |order: &Rc<Order>| {
        if is_working_opening_row(order, entry_side, &book.orders) {
            owns_entry_bracket
                .as_ref()
                .is_none_or(|owns| (owns.0)(BracketEntry::Order(order)))
        } else {
            state.owns_auto_stop(order, &book.orders, account, now)
        }
    };
    tightened.orders = tightened
        .orders
        .iter()
        .enumerate()
        .map(|(i, order)| match book.orders.get(i) {
            Some(before) if !Rc::ptr_eq(order, before) && !owns(before) => Rc::clone(before),
            _ => Rc::clone(order),
        })
        .collect();
    tightened
}

/// TS: withOwnEntryStopsShown. The send's own book with auto stop loss's entries at the stop their
/// row shows (TEAL-736): the tighten's amend of an own entry reserves nothing, so the reservation
/// still holds the bracket it was sent with. An entry that may have filled, or whose bracket an
/// amend removed or nobody read, keeps the reservation's.
// ports JS `!(a > b)`, which NaN satisfies
#[allow(clippy::neg_cmp_op_on_partial_ord)]
pub fn with_own_entry_stops_shown(
    state: &AutoStopState,
    book: &Book,
    account: &str,
    side: PositionSide,
    now: f64,
) -> Book {
    let entry_side = entry_side_of(side);
    let owns_entry_bracket = owns_entry_bracket_of(state, book, account, side, now);
    let shown: Vec<Rc<Order>> = book
        .orders
        .iter()
        .filter(|order| {
            order.stop_loss.is_some_and(|stop| stop > 0.0)
                && !(order.filled > 0.0)
                && is_working_opening_row(order, entry_side, &book.orders)
                && owns_entry_bracket
                    .as_ref()
                    .is_none_or(|owns| (owns.0)(BracketEntry::Order(order)))
                && book.bracket_stop_of.as_ref().map(|of| of(order)) != Some(Some(None))
                && !book.bracket_unread_of.as_ref().is_some_and(|of| of(order))
                && !book
                    .worst_fill_of
                    .as_ref()
                    .is_some_and(|of| of(order).is_some())
        })
        .cloned()
        .collect();
    if shown.is_empty() {
        return book.clone();
    }
    let shown = Rc::new(shown);
    let shown_stop = {
        let shown = shown.clone();
        move |order: &Rc<Order>| {
            shown
                .iter()
                .any(|row| Rc::ptr_eq(row, order))
                .then_some(order.stop_loss)
                .flatten()
        }
    };
    let bracket_stop_of = {
        let inner = book.bracket_stop_of.clone();
        let shown_stop = shown_stop.clone();
        Rc::new(move |order: &Rc<Order>| match shown_stop(order) {
            Some(stop) => Some(Some(stop)),
            None => inner.as_ref().and_then(|of| of(order)),
        }) as OrderHook<Option<Option<f64>>>
    };
    let known_stops_of = {
        let inner = book.known_stops_of.clone();
        Rc::new(move |order: &Rc<Order>| match shown_stop(order) {
            Some(stop) => Some(vec![stop]),
            None => inner.as_ref().and_then(|of| of(order)),
        }) as OrderHook<Option<Vec<f64>>>
    };
    Book {
        bracket_stop_of: Some(bracket_stop_of),
        known_stops_of: Some(known_stops_of),
        ..book.clone()
    }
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
        /// The runtime message `outcome`'s text is, where autoStopWorded reworded it (its
        /// `message_info` is then `None`).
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
            AutoStopOpening::Refused(refused) => refused_at = Some(refused.price),
            // with legs, `flat` is an order that only closes: the gate decides it as it is
            AutoStopOpening::None(none)
                if none.reason == AutoStopNoneReason::Flat && !candidate.legs.is_empty() => {}
            AutoStopOpening::None(none) => {
                let reason = AutoStopRefusalReason::from(none.reason);
                return OpeningDecision::Refuse {
                    reason,
                    message: auto_stop_refusal(reason, symbol, side, none.blocked_by.as_ref()),
                };
            }
        }
    }
    let stop_at = auto_stop.as_ref().map(|at| at.price).or(refused_at);
    let decision_book = match stop_at {
        Some(stop_at) if preview || refused_at.is_some() => {
            tightened_book(state, book, account, side, stop_at, now)
        }
        _ if auto_stop.is_some() => with_own_entry_stops_shown(state, book, account, side, now),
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
    let worded = auto_stop_loss
        .then(|| auto_stop_wording(&decided))
        .flatten();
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
