//! TS: enforcedRiskOpening.ts (`decideEnforcedRiskOpening`), and pastMaxLossAlone from
//! enforcedRiskAutoStopExclusion.ts. The read-only admission an opening order is sent or previewed on.

use std::rc::Rc;

use safe_cex_num::{js_number_string, math_min, round_down_to_multiple};

use super::maintainer::{CorePricing, Pricing, same_price};
use super::messages::{self, Param, RuntimeMessage};
use super::state::{
    AutoStopState, HostPosition, holds_one_whole_stop, is_full_stop, is_loss_stop_for,
    stop_trigger_of, takes_whole_stop_alone,
};
use crate::attached_legs::{is_waiting_entry_leg, is_working_opening_row};
use crate::core::auto_stop::{auto_stop_add_floor, auto_stop_entry_bound, auto_stop_entry_prices};
use crate::core::exposure::valid_price;
use crate::currency::native_position_size;
use crate::native_size_text::native_size_text;
use crate::types::{
    AutoStopBlock, AutoStopBlockKind, AutoStopNoneReason, AutoStopOpening, AutoStopOpeningAt,
    AutoStopOpeningOptions, AutoStopOptions, AutoStopOrRefused, Book, BracketEntry, Candidate,
    CandidateHead, Decision, GateMode, HostFn, Leg, Literal, Market, NotSentOutcome, Order,
    OrderHook, OrderSide, OrderStatus, OrderType, Outcome, OwnsEntryBracket, OwnsStop,
    PositionSide, Refusal,
};
use crate::venues::{AttachedStopHeld, attached_stop_held_by};
use crate::{auto_stop_book, auto_stop_opening, enforce_opening_risk};

/// TS: AutoStopRefusalReason. The core's `none` reasons, and the host's own.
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
    /// The host's own: an entry's attached stop would have to move and cannot (TEAL-1004).
    AttachedStop,
    AttachedStopUnread,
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
            AutoStopNoneReason::StopLimit => AutoStopRefusalReason::StopLimit,
        }
    }
}

impl From<AttachedStopHeld> for AutoStopRefusalReason {
    fn from(held: AttachedStopHeld) -> Self {
        match held {
            AttachedStopHeld::AttachedStop => AutoStopRefusalReason::AttachedStop,
            AttachedStopHeld::AttachedStopUnread => AutoStopRefusalReason::AttachedStopUnread,
        }
    }
}

/// TS: holdsPositionOn. Whether the book holds a position on that side; one of unknown size is not held.
fn holds_position_on(book: &Book, side: PositionSide) -> bool {
    book.positions.iter().any(|position| {
        position.side == side
            && native_position_size(position, &book.ctx.market)
                .is_some_and(|size| size.is_finite() && size > 0.0)
    })
}

/// TS: AUTO_STOP_REFUSALS. `blocked_by` names what keeps the stop from sitting nearer (TEAL-736).
/// Reduce or close is offered only where `holds_position` (TEAL-626).
pub fn auto_stop_refusal(
    reason: AutoStopRefusalReason,
    symbol: &str,
    side: PositionSide,
    blocked_by: Option<&AutoStopBlock>,
    holds_position: bool,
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
        AutoStopRefusalReason::PastMaxLoss => {
            match (blocked(AutoStopBlockKind::Entry), holds_position) {
                (Some(price), true) => messages::auto_past_max_loss_past_entry(price),
                (Some(price), false) => messages::auto_past_max_loss_past_entry_no_position(price),
                (None, true) => messages::auto_past_max_loss(),
                (None, false) => messages::auto_past_max_loss_no_position(),
            }
        }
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
        AutoStopRefusalReason::AttachedStop => messages::auto_tighten_failed(Param::reason(
            messages::auto_attached_move_unsupported().into(),
        )),
        AutoStopRefusalReason::AttachedStopUnread => messages::auto_move_stuck(),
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
pub fn auto_stop_worded(outcome: Outcome, market: &Market) -> Outcome {
    match auto_stop_wording(&outcome, market) {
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
pub fn auto_stop_wording(outcome: &Outcome, market: &Market) -> Option<RuntimeMessage> {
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
                            native_size_text(entry.native_size, market),
                            js_number_string(entry.price)
                        )
                    })
                    .collect();
                messages::auto_unstopped_entries(&entries.join(", "))
            }),
    }
}

fn position_side_of(side: OrderSide) -> PositionSide {
    match side {
        OrderSide::Buy => PositionSide::Long,
        OrderSide::Sell => PositionSide::Short,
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

/// The id of the row `with_stop_to_come` adds; no venue order carries it.
const STOP_TO_COME: &str = "auto-stop-to-come:stop";

/// TS: stopStillToCome. Whether auto stop loss will still place the open side's stop: its own stops
/// leave part of the position bare.
fn stop_still_to_come(
    state: &mut AutoStopState,
    book: &Book,
    account: &str,
    side: PositionSide,
    exchange_name: Option<&str>,
    now: f64,
) -> bool {
    let market = &book.ctx.market;
    let symbol = market.symbol.as_str();
    let Some(exchange_name) = exchange_name.filter(|name| takes_whole_stop_alone(name)) else {
        return false;
    };
    let Some(position) = book
        .positions
        .iter()
        .find(|p| p.symbol == symbol && p.side == side && p.contracts != 0.0)
    else {
        return false;
    };
    if holds_one_whole_stop(exchange_name)
        && state
            .trader_full_slot_stop(account, &book.orders, symbol, side, exchange_name, now)
            .is_some()
    {
        return false;
    }
    let working =
        |o: &&Rc<Order>| o.status == OrderStatus::Open && is_loss_stop_for(o, symbol, side);
    // one that may be another session's or the trader's: nothing is placed beside it until its owner is known
    for order in book.orders.iter().filter(working) {
        if state
            .auto_stop_ownership_pending(order, account, exchange_name, now)
            .is_some()
        {
            return false;
        }
    }
    let own: Vec<&Rc<Order>> = book
        .orders
        .iter()
        .filter(working)
        .filter(|o| {
            !state.is_resting_entry_stop(o, &book.orders, account)
                && state.owns_auto_stop(o, &book.orders, account, now)
        })
        .collect();
    if own.iter().any(|o| is_full_stop(o)) {
        return false;
    }
    let covered: f64 = own.iter().map(|o| (book.native_remaining)(o)).sum();
    native_position_size(position, market)
        .is_some_and(|size| size > 0.0 && covered < size * (1.0 - 1e-9))
}

/// TS: withStopsToCome, for the stop an open side does not have yet (TEAL-1049): shown as a row the
/// core can move, looser than any price it tries. The web also shows its own sends no row shows yet;
/// that needs the page's send record, which no host of this crate keeps.
fn with_stop_to_come(
    state: &mut AutoStopState,
    book: &Book,
    account: &str,
    side: PositionSide,
    exchange_name: Option<&str>,
    now: f64,
) -> Option<Rc<Order>> {
    let market = &book.ctx.market;
    let tick = market.precision.price;
    let reference = book.reference_price.filter(|at| valid_price(Some(*at)))?;
    if !valid_price(Some(tick))
        || !stop_still_to_come(state, book, account, side, exchange_name, now)
    {
        return None;
    }
    let (stop_side, price) = match side {
        PositionSide::Long => (OrderSide::Sell, tick),
        PositionSide::Short => (
            OrderSide::Buy,
            round_down_to_multiple(reference * 100.0, tick),
        ),
    };
    Some(Rc::new(Order {
        id: STOP_TO_COME.to_owned(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: market.symbol.clone(),
        order_type: OrderType::StopLoss,
        side: stop_side,
        price,
        amount: 0.0,
        filled: 0.0,
        remaining: 0.0,
        reduce_only: true,
        close: Some(true),
        client_order_id: None,
        last_update: 0.0,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }))
}

/// TS: tightenedBook. The book an opening is decided on: every stop auto stop loss moves behind it at
/// the new price, landed or not (TEAL-1049), with the trader's own stops and entry brackets put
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
        if is_working_opening_row(order, entry_side, &book.orders, book.leg_of.as_ref()) {
            owns_entry_bracket
                .as_ref()
                .is_none_or(|owns| (owns.0)(BracketEntry::Order(order)))
        } else {
            order.id == STOP_TO_COME || state.owns_auto_stop(order, &book.orders, account, now)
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

/// TS: EnforcedRiskOpeningOptions.
#[derive(Clone, Copy, Debug)]
pub struct OpeningOptions<'a> {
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

/// TS: ownAttachedStops. Every stop attached to auto stop loss's own resting entries on the side, where
/// it may rest: on its own row, on the entry's, or in the entry's reservation. A market entry's stop is
/// the position's once it fills, so it never counts, though some venues list the order before the fill.
/// The web also reads its own sends no row shows yet, which no host of this crate keeps.
fn own_attached_stops(
    state: &AutoStopState,
    book: &Book,
    account: &str,
    side: PositionSide,
    now: f64,
) -> Vec<f64> {
    let symbol = book.ctx.market.symbol.as_str();
    let mut at: Vec<Option<f64>> = Vec::new();
    let is_market = |id: &str| {
        book.orders
            .iter()
            .any(|o| o.order_type == OrderType::Market && o.id == id)
    };
    for order in book.orders.iter().filter(|o| o.symbol == symbol) {
        // KuCoin's row names its entry only in its id
        let entry_id = order
            .parent_id
            .as_deref()
            .or_else(|| order.id.split("__").next());
        if is_market(&order.id) || entry_id.is_some_and(is_market) {
            continue;
        }
        if is_working_opening_row(
            order,
            entry_side_of(side),
            &book.orders,
            book.leg_of.as_ref(),
        ) {
            if state.is_own_entry(order, account) {
                at.extend([order.stop_loss, reserved_bracket(book, order)]);
                let known = book.known_stops_of.as_ref().and_then(|of| of(order));
                at.extend(known.unwrap_or_default().into_iter().map(Some));
            }
        } else if order.status == OrderStatus::Open
            && state.is_resting_entry_stop(order, &book.orders, account)
            && is_loss_stop_for(order, symbol, side)
            && state.owns_auto_stop(order, &book.orders, account, now)
        {
            at.push(stop_trigger_of(order));
        }
    }
    at.into_iter()
        .flatten()
        .filter(|at| valid_price(Some(*at)))
        .collect()
}

/// The bracket `order`'s reservation holds.
fn reserved_bracket(book: &Book, order: &Rc<Order>) -> Option<f64> {
    book.bracket_stop_of
        .as_ref()
        .and_then(|of| of(order))
        .flatten()
        .filter(|stop| valid_price(Some(*stop)))
}

/// TS: withReservedStopsShown, `None` where it changes nothing. The book with each own entry's stop on its row where only its
/// reservation knows it, as most engines report one: the core moves only a stop the row
/// shows.
fn with_reserved_stops_shown(state: &AutoStopState, book: &Book, account: &str) -> Option<Book> {
    let mut originals: Vec<(Rc<Order>, Rc<Order>)> = Vec::new();
    let orders = book
        .orders
        .iter()
        .map(|order| {
            let own = state.is_own_entry(order, account);
            match reserved_bracket(book, order) {
                Some(reserved) if own && !valid_price(order.stop_loss) => {
                    let shown = Rc::new(Order {
                        stop_loss: Some(reserved),
                        ..(**order).clone()
                    });
                    originals.push((Rc::clone(&shown), Rc::clone(order)));
                    shown
                }
                _ => Rc::clone(order),
            }
        })
        .collect();
    if originals.is_empty() {
        return None;
    }
    /// The hooks are keyed by row: a shown row answers as the one it stands for.
    fn by_row<T: 'static>(
        hook: &OrderHook<T>,
        originals: &Rc<Vec<(Rc<Order>, Rc<Order>)>>,
    ) -> OrderHook<T> {
        let (hook, originals) = (Rc::clone(hook), Rc::clone(originals));
        Rc::new(move |order| {
            let original = originals
                .iter()
                .find(|(shown, _)| Rc::ptr_eq(shown, order))
                .map_or(order, |(_, original)| original);
            hook(original)
        })
    }
    let originals = Rc::new(originals);
    Some(Book {
        orders,
        native_remaining: by_row(&book.native_remaining, &originals),
        bracket_stop_of: book.bracket_stop_of.as_ref().map(|h| by_row(h, &originals)),
        known_stops_of: book.known_stops_of.as_ref().map(|h| by_row(h, &originals)),
        bracket_unread_of: book
            .bracket_unread_of
            .as_ref()
            .map(|h| by_row(h, &originals)),
        worst_fill_of: book.worst_fill_of.as_ref().map(|h| by_row(h, &originals)),
        entry_stop_replacement_of: book
            .entry_stop_replacement_of
            .as_ref()
            .map(|h| by_row(h, &originals)),
        leg_of: book.leg_of.as_ref().map(|h| by_row(h, &originals)),
        ..book.clone()
    })
}

/// TS: withoutOwnEntryStops, `None` where it changes nothing. The book without the stop rows of auto stop loss's own
/// resting entries. Only for the reason of an add already refused: no add is ever admitted on it.
fn without_own_entry_stops(state: &AutoStopState, book: &Book, account: &str) -> Option<Book> {
    let entries: Vec<_> = book
        .orders
        .iter()
        .filter(|order| {
            order.status != OrderStatus::Canceling && state.is_own_entry(order, account)
        })
        .collect();
    let orders: Vec<_> = book
        .orders
        .iter()
        .filter(|order| {
            order.order_type != OrderType::StopLoss
                || !entries
                    .iter()
                    .any(|entry| is_waiting_entry_leg(order, std::slice::from_ref(*entry)))
        })
        .cloned()
        .collect();
    (orders.len() != book.orders.len()).then(|| Book {
        orders,
        ..book.clone()
    })
}

/// TS: decideEnforcedRiskOpening, for a send and a preview alike: with auto stop loss's stops where
/// they go once the order is sent (TEAL-1049). The README names what a host that sends on it must
/// add. TS default: `autoStopLoss` false. `positions` are the book's
/// rows with their liquidation price, which the crate's `Position` does not carry; `now` is the
/// clock `ownsAutoStop` reads.
///
/// Refuses an order that counts on a move no pass can make (TEAL-1004): it goes out before the stop
/// follows it, so a resting entry's stop would stay behind for good. That is the reason given only
/// where the same order goes through once those stops could move; otherwise what refuses it there is.
#[allow(clippy::too_many_arguments)]
pub fn decide_enforced_risk_opening(
    state: &mut AutoStopState,
    as_read: &Book,
    candidate: &Candidate,
    mode: GateMode,
    auto_stop_loss: bool,
    options: OpeningOptions<'_>,
    positions: &[HostPosition],
    now: f64,
) -> OpeningDecision {
    let (decided, moved_to) = decide_opening(
        state,
        as_read,
        candidate,
        mode,
        auto_stop_loss,
        options,
        positions,
        now,
    );
    let Some(held_by) = options.exchange_name.and_then(attached_stop_held_by) else {
        return decided;
    };
    if !auto_stop_loss
        || candidate.reduce_only == Some(true)
        || candidate.closes_position == Some(true)
    {
        return decided;
    }
    let side = position_side_of(candidate.side);
    let attached = own_attached_stops(state, as_read, options.account, side, now);
    if attached.is_empty() {
        return decided;
    }
    let shown = with_reserved_stops_shown(state, as_read, options.account);
    let (if_movable, moved_to) = match &shown {
        Some(shown) => decide_opening(
            state,
            shown,
            candidate,
            mode,
            auto_stop_loss,
            options,
            positions,
            now,
        ),
        None => (decided.clone(), moved_to),
    };
    let sends = |decision: &OpeningDecision| {
        matches!(
            decision,
            OpeningDecision::Decision {
                outcome: Outcome::Sent(_),
                ..
            }
        )
    };
    let market = &as_read.ctx.market;
    let some_stay_behind = |to: Option<f64>| {
        to.is_some_and(|to| {
            attached.iter().any(|&at| {
                let looser = match side {
                    PositionSide::Long => at < to,
                    PositionSide::Short => at > to,
                };
                looser && !same_price(Some(at), to, market)
            })
        })
    };
    let reason = AutoStopRefusalReason::from(held_by);
    let held = || OpeningDecision::Refuse {
        reason,
        message: auto_stop_refusal(reason, &market.symbol, side, None, true),
    };
    if !sends(&if_movable) {
        // refused either way: this only picks the reason (TEAL-1404)
        let book = shown.as_ref().unwrap_or(as_read);
        let Some(bare) = without_own_entry_stops(state, book, options.account) else {
            return if_movable;
        };
        let (if_rows_moved, to) = decide_opening(
            state,
            &bare,
            candidate,
            mode,
            auto_stop_loss,
            options,
            positions,
            now,
        );
        return if sends(&if_rows_moved) && some_stay_behind(to) {
            held()
        } else {
            if_movable
        };
    }
    if some_stay_behind(moved_to) {
        held()
    } else {
        decided
    }
}

/// TS: decideOpening. The decision, and the price the side's own stops are taken as moved to.
#[allow(clippy::too_many_arguments)]
fn decide_opening(
    state: &mut AutoStopState,
    as_read: &Book,
    candidate: &Candidate,
    mode: GateMode,
    auto_stop_loss: bool,
    options: OpeningOptions<'_>,
    positions: &[HostPosition],
    now: f64,
) -> (OpeningDecision, Option<f64>) {
    let OpeningOptions {
        account,
        exchange_name,
    } = options;
    let side = position_side_of(candidate.side);
    let symbol = as_read.ctx.market.symbol.as_str();
    let moves = auto_stop_loss
        && candidate.reduce_only != Some(true)
        && candidate.closes_position != Some(true);
    let to_come = if moves {
        with_stop_to_come(state, as_read, account, side, exchange_name, now)
    } else {
        None
    };
    let state = &*state;
    let mut shown = as_read.clone();
    shown.orders.extend(to_come.clone());
    let book = &shown;
    let mut auto_stop: Option<AutoStopOpeningAt> = None;
    let mut refused_at: Option<f64> = None;
    // the add floor the core named on its refusal (TEAL-844): the floor's only if the gate refuses
    let mut refused_floor: Option<f64> = None;
    if moves {
        let mut core_book = state.core_book_of(as_read, account, symbol, side, exchange_name, now);
        core_book.orders.extend(to_come);
        let owned =
            state.auto_stop_options_of(account, &as_read.orders, positions, symbol, side, now);
        let owns_stop: Option<OwnsStop> = owned.owns_stop.map(|owns| {
            HostFn(
                Rc::new(move |order: &Order| order.id == STOP_TO_COME || (owns.0)(order))
                    as Rc<dyn Fn(&Order) -> bool>,
            )
        });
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
            owns_stop,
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
                    _ => auto_stop_refusal(
                        reason,
                        symbol,
                        side,
                        none.blocked_by.as_ref(),
                        holds_position_on(as_read, side),
                    ),
                };
                return (OpeningDecision::Refuse { reason, message }, None);
            }
        }
    }
    let stop_at = auto_stop.as_ref().map(|at| at.price).or(refused_at);
    let decision_book = match stop_at {
        Some(stop_at) => tightened_book(state, book, account, side, stop_at, now),
        None => as_read.clone(),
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
        Outcome::NotSent(_) if auto_stop_loss => {
            refused_wording(&decided, refused_floor, &book.ctx.market)
        }
        Outcome::NotSent(_) => None,
    };
    let outcome = match &worded {
        Some(message) => worded_with(decided, message),
        None => decided,
    };
    let auto_sized = auto_stop
        .as_ref()
        .is_some_and(|at| at.sent_size < at.requested_size * (1.0 - 1e-9));
    let decision = OpeningDecision::Decision {
        outcome,
        worded,
        candidate: admitted,
        auto_stop,
        auto_sized,
    };
    (decision, stop_at)
}

/// Whether one lot of each of `candidate`'s legs is admitted on the real book (the trader's stops
/// back) with its stop at the nearest tick past every entry the core's search walks past: the
/// market, the working entries, the extra entries and the order's own legs (TEAL-858).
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
    let entry_prices = auto_stop_entry_prices(book, side, &candidate.legs);
    // an unreadable entry price leaves the core reading `unknown`, which names no floor
    if entry_prices.iter().any(|price| !valid_price(Some(*price))) {
        return false;
    }
    let nearest = auto_stop_entry_bound(&entry_prices, reference, tick, side == PositionSide::Long);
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
/// floor's (TEAL-844) only where the gate refuses there over the max loss, or beside sized stops
/// alone for want of one it could carry there, and after
/// `auto_stop_wording`'s own reasons. The gate decides on the real book, the trader's stops back,
/// so any other refusal (a stop past the market, an unread bracket) and a refuse-mode cap, which
/// found a size that fits, keep the gate's message.
pub(crate) fn refused_wording(
    outcome: &Outcome,
    refused_floor: Option<f64>,
    market: &Market,
) -> Option<RuntimeMessage> {
    auto_stop_wording(outcome, market).or_else(|| match (outcome, refused_floor) {
        (Outcome::NotSent(not_sent), Some(percent))
            if matches!(
                &not_sent.decision,
                Decision::Refuse(refuse)
                    if matches!(
                        refuse.reason,
                        Refusal::OverRisked
                            | Refusal::ExceedsMaxLoss
                            | Refusal::NeedsAttachedStop
                    )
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
    judge_max_loss_alone(&CorePricing, book, side) == Some(true)
}

/// [`past_max_loss_alone`], or `None` where the book cannot say: its positions, price or costs are
/// not known. TS answers false there too, so a caller that acts on "within" asks this instead.
pub fn judge_max_loss_alone(
    pricing: &dyn Pricing,
    book: &Book,
    side: PositionSide,
) -> Option<bool> {
    let mut alone = book.clone();
    alone.orders = Vec::new();
    alone.extra_entries = Some(Vec::new());
    match pricing.auto_stop_price(&alone, side, &AutoStopOptions::default()) {
        AutoStopOrRefused::None(none) => match none.reason {
            AutoStopNoneReason::PastMaxLoss | AutoStopNoneReason::NoFit => Some(true),
            AutoStopNoneReason::Liquidation => Some(false),
            AutoStopNoneReason::Unknown
            | AutoStopNoneReason::Flat
            | AutoStopNoneReason::StopLimit
            | AutoStopNoneReason::NotEnforced => None,
        },
        AutoStopOrRefused::Price(_) => Some(false),
        AutoStopOrRefused::Refused(_) => None,
    }
}

#[cfg(test)]
#[path = "opening_tests.rs"]
mod tests;
