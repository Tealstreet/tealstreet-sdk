//! TS: enforcedRiskOpening.ts (`decideEnforcedRiskOpening`), and pastMaxLossAlone from
//! enforcedRiskAutoStopExclusion.ts. The read-only admission an opening order is sent or previewed on.

use std::rc::Rc;

use safe_cex_num::{js_number_string, math_min};

use super::maintainer::{can_move_attached_stop, own_working_entries, tighten_needs_attached_move};
use super::messages::{self, Param, RuntimeMessage};
use super::state::{AutoStopState, HostPosition};
use crate::attached_legs::is_working_opening_row;
use crate::core::auto_stop::{auto_stop_add_floor, auto_stop_entry_bound, auto_stop_entry_prices};
use crate::core::exposure::valid_price;
use crate::types::{
    AutoStopBlock, AutoStopBlockKind, AutoStopNoneReason, AutoStopOpening, AutoStopOpeningAt,
    AutoStopOpeningOptions, AutoStopOptions, AutoStopOrRefused, Book, BracketEntry, Candidate,
    CandidateHead, Decision, GateMode, Leg, Literal, NotSentOutcome, Order, OrderHook, OrderSide,
    Outcome, OwnsEntryBracket, PositionSide, Refusal,
};
use crate::{
    auto_stop_book, auto_stop_entry_bracket_movable, auto_stop_opening, auto_stop_price,
    enforce_opening_risk,
};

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
    /// The host's own: the venue cannot move an entry's attached stop (TEAL-1004).
    AttachedStop,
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
        // the tighten's own refusal, word for word (TS `tightenFailedMessage`)
        AutoStopRefusalReason::AttachedStop => messages::auto_tighten_failed(Param::reason(
            messages::auto_attached_move_unsupported().into(),
        )),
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
/// auto stop loss's though no stop rule names it. Where the venue cannot move an attached stop, every
/// entry and attached stop is put back (TEAL-1004).
pub fn tightened_book(
    state: &AutoStopState,
    book: &Book,
    account: &str,
    side: PositionSide,
    price: f64,
    exchange_name: Option<&str>,
    now: f64,
) -> Book {
    let moves_attached = can_move_attached_stop(exchange_name);
    let mut tightened = auto_stop_book(book, side, price, None);
    let entry_side = entry_side_of(side);
    let owns_entry_bracket = owns_entry_bracket_of(state, book, account, side, now);
    let owns = |order: &Rc<Order>| {
        if is_working_opening_row(order, entry_side, &book.orders, book.leg_of.as_ref()) {
            moves_attached
                && owns_entry_bracket
                    .as_ref()
                    .is_none_or(|owns| (owns.0)(BracketEntry::Order(order)))
        } else {
            (moves_attached || !order.is_attached())
                && state.owns_auto_stop(order, &book.orders, account, now)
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
/// still holds the bracket it was sent with. Which entries move is the core's rule
/// (`auto_stop_entry_bracket_movable`); any other keeps the
/// reservation's.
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
                && is_working_opening_row(order, entry_side, &book.orders, book.leg_of.as_ref())
                && owns_entry_bracket
                    .as_ref()
                    .is_none_or(|owns| (owns.0)(BracketEntry::Order(order)))
                && auto_stop_entry_bracket_movable(book, side, order)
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
    /// The order carries the trader's own stop on an auto stop loss side: the tighten still runs
    /// before its send. TS default false.
    pub own_stop_under_auto: bool,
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

/// TS: priceAutoStopOpening. The core's answer for the order as auto stop loss sizes and stops it.
fn price_auto_stop_opening(
    state: &AutoStopState,
    book: &Book,
    candidate: &Candidate,
    account: &str,
    exchange_name: Option<&str>,
    positions: &[HostPosition],
    now: f64,
) -> AutoStopOpening {
    let side = position_side_of(candidate.side);
    let symbol = book.ctx.market.symbol.as_str();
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
    auto_stop_opening(&core_book, side, &candidate.legs, &opening_options)
}

fn position_side_of(side: OrderSide) -> PositionSide {
    match side {
        OrderSide::Buy => PositionSide::Long,
        OrderSide::Sell => PositionSide::Short,
    }
}

fn sends(decision: &OpeningDecision) -> bool {
    matches!(
        decision,
        OpeningDecision::Decision {
            outcome: Outcome::Sent(_),
            ..
        }
    )
}

/// The bracket `order`'s reservation holds.
fn reserved_bracket(book: &Book, order: &Rc<Order>) -> Option<f64> {
    book.bracket_stop_of
        .as_ref()
        .and_then(|of| of(order))
        .flatten()
        .filter(|stop| valid_price(Some(*stop)))
}

/// TS: withReservedStopsShown. The book with each own entry's stop on its row where only its
/// reservation knows it, as the engine reports a Hyperliquid one: the core moves only a stop the row
/// shows.
fn with_reserved_stops_shown(book: &Book, entries: &[Rc<Order>]) -> Book {
    let mut originals: Vec<(Rc<Order>, Rc<Order>)> = Vec::new();
    let orders = book
        .orders
        .iter()
        .map(|order| {
            let own = entries.iter().any(|entry| Rc::ptr_eq(entry, order));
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
        return book.clone();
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
    Book {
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
    }
}

/// TS: decideEnforcedRiskOpening. [`decide_opening`] for the order's venue. Where it cannot move an
/// attached stop (TEAL-1004) the send's tighten refuses an order that needs one moved, before the gate
/// reads a book, so a preview refuses it too. The venue is named only where the same order goes
/// through once those stops could move: otherwise what refuses it there is the reason.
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
        own_stop_under_auto,
    } = options;
    let decided = decide_opening(
        state,
        book,
        candidate,
        mode,
        auto_stop_loss,
        options,
        positions,
        now,
    );
    if can_move_attached_stop(exchange_name)
        || !(auto_stop_loss || own_stop_under_auto)
        || candidate.reduce_only == Some(true)
        || candidate.closes_position == Some(true)
    {
        return decided;
    }
    let market = &book.ctx.market;
    let side = position_side_of(candidate.side);
    let priced = match price_auto_stop_opening(
        state,
        book,
        candidate,
        account,
        exchange_name,
        positions,
        now,
    ) {
        AutoStopOpening::Price(at) => Some(at.price),
        _ => None,
    };
    let held = priced.is_some_and(|price| {
        tighten_needs_attached_move(
            state,
            &book.orders,
            account,
            market,
            side,
            price,
            exchange_name,
            now,
        )
    });
    if sends(&decided) && !(preview && held) {
        return decided;
    }
    // priced, and no attached stop in the way: something else refuses it. An order with the trader's
    // own stop is decided at that stop once the tighten let it through
    if !held && (own_stop_under_auto || priced.is_some()) {
        return decided;
    }
    let entries: Vec<Rc<Order>> =
        own_working_entries(state, &book.orders, account, &market.symbol, side)
            .cloned()
            .collect();
    if !held
        && !entries
            .iter()
            .any(|o| valid_price(o.stop_loss) || reserved_bracket(book, o).is_some())
    {
        return decided;
    }
    let shown = with_reserved_stops_shown(book, &entries);
    // an order with the trader's own stop is sent with it: once the side's stops moved, the gate
    // decides it at that stop
    let (movable_book, own_stop) = match priced {
        Some(price) if own_stop_under_auto => (
            tightened_book(state, &shown, account, side, price, None, now),
            true,
        ),
        _ => (shown, false),
    };
    let if_movable = decide_opening(
        state,
        &movable_book,
        candidate,
        mode,
        !own_stop,
        OpeningOptions {
            preview: !own_stop,
            account,
            exchange_name: None,
            own_stop_under_auto: false,
        },
        positions,
        now,
    );
    if !sends(&if_movable) {
        return if_movable;
    }
    let reason = AutoStopRefusalReason::AttachedStop;
    OpeningDecision::Refuse {
        reason,
        message: auto_stop_refusal(reason, &market.symbol, side, None),
    }
}

/// TS: decideOpening. TS default: `autoStopLoss` false. `positions` are the book's
/// rows with their liquidation price, which the crate's `Position` does not carry; `now` is the
/// clock `ownsAutoStop` reads.
#[allow(clippy::too_many_arguments)]
fn decide_opening(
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
        own_stop_under_auto: _,
    } = options;
    let side = position_side_of(candidate.side);
    let symbol = book.ctx.market.symbol.as_str();
    let mut auto_stop: Option<AutoStopOpeningAt> = None;
    let mut refused_at: Option<f64> = None;
    // the add floor the core named on its refusal (TEAL-844): the floor's only if the gate refuses
    let mut refused_floor: Option<f64> = None;
    if auto_stop_loss
        && candidate.reduce_only != Some(true)
        && candidate.closes_position != Some(true)
    {
        match price_auto_stop_opening(
            state,
            book,
            candidate,
            account,
            exchange_name,
            positions,
            now,
        ) {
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
                            && smallest_fits_nearer(
                                state,
                                book,
                                candidate,
                                side,
                                account,
                                exchange_name,
                                now,
                            ) =>
                    {
                        messages::auto_no_fit_distance(percent)
                    }
                    _ => auto_stop_refusal(reason, symbol, side, none.blocked_by.as_ref()),
                };
                return OpeningDecision::Refuse { reason, message };
            }
        }
    }
    let stop_at = auto_stop.as_ref().map(|at| at.price).or(refused_at);
    let decision_book = match stop_at {
        // TS previewBook: entries the venue cannot tighten are priced as the send prices them, at the
        // stop their row shows
        Some(stop_at)
            if refused_at.is_none() && preview && !can_move_attached_stop(exchange_name) =>
        {
            let shown = with_own_entry_stops_shown(state, book, account, side, now);
            tightened_book(state, &shown, account, side, stop_at, exchange_name, now)
        }
        Some(stop_at) if preview || refused_at.is_some() => {
            tightened_book(state, book, account, side, stop_at, exchange_name, now)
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
    // Codex review of #4414: the core named the floor on its own book; it is the floor's only where
    // the smallest add fits nearer than it on the real book, the trader's stops back
    let refused_floor = refused_floor.filter(|_| {
        matches!(decided, Outcome::NotSent(_))
            && smallest_fits_nearer(state, book, &admitted, side, account, exchange_name, now)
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
/// back) with its stop at the nearest tick past every entry the core's search walks past: the
/// market, the working entries, the extra entries and the order's own legs (TEAL-858).
fn smallest_fits_nearer(
    state: &AutoStopState,
    book: &Book,
    candidate: &Candidate,
    side: PositionSide,
    account: &str,
    exchange_name: Option<&str>,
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
            &tightened_book(state, book, account, side, nearest, exchange_name, now),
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
