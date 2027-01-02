//! TS: enforcedRiskReservations.ts. Every opening send the gate admits, reserved against the budget
//! (design §4.4) and released only on evidence tied to that send: not sent, its own fills absorbed,
//! a fresh venue read, or the trader's Clear. Pure state the host keeps in memory.
//!
//! Identity: TS finds a send or journal in the state and replaces it by `===`; here the internal
//! helpers take its index in `sends` / `journals` instead. The book side keeps `Rc` identity.

use std::fmt;
use std::rc::Rc;

use safe_cex_num::{math_max, math_max_of, math_min};
use serde::{Deserialize, Serialize};

use crate::core::exposure::is_working_opening_order;
use crate::types::{
    Book, EntryStopReplacementScope, Fill, Order, OrderSide, OrderStatus, OrderType,
    ReservationRef, WorkingEntry, nullable,
};

/// TS: ReservationTerms. The terms a reservation is priced at.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReservationTerms {
    pub price: f64,
    pub native_size: f64,
    pub market_filled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<f64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub amended: bool,
}

/// TS: ReservationLeg. One-way mode's signed net size, or a hedge mode leg.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReservationLeg {
    Net,
    Long,
    Short,
}

/// TS: ReservationPriorFill.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReservationPriorFill {
    pub price: f64,
    pub market_filled: bool,
}

/// TS: ReservationPendingAmend. An amend not yet answered.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReservationPendingAmend {
    pub amend_id: String,
    pub terms: ReservationTerms,
    #[serde(default, with = "nullable", skip_serializing_if = "Option::is_none")]
    pub bracket_stop: Option<Option<f64>>,
}

/// `EnforcedRiskReservation.confirmedBracket`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfirmedBracket {
    pub stop: f64,
    pub read_after: f64,
}

/// `EnforcedRiskReservation.lateConfirmable`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LateConfirmable {
    pub amend_id: String,
    pub stop: f64,
}

/// TS: EnforcedRiskReservation (extends ReservationTerms, flattened as `terms`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reservation {
    #[serde(flatten)]
    pub terms: ReservationTerms,
    pub send_id: String,
    pub venue_order_ids: Vec<String>,
    pub client_ids: Vec<String>,
    pub account: String,
    pub symbol: String,
    pub side: OrderSide,
    pub leg: ReservationLeg,
    #[serde(default, with = "nullable", skip_serializing_if = "Option::is_none")]
    pub bracket_stop: Option<Option<f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_brackets: Option<Vec<f64>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bracket_unread: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_bracket: Option<ConfirmedBracket>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub late_confirmable: Option<LateConfirmable>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub close_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_after: Option<f64>,
    /// It rests and none of its fills was heard since it was reserved, so an early journal does not speak for it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rests_unfilled: bool,
    /// The position a send that rested judges its own fills from, beside an early journal; null when not known.
    #[serde(default, with = "nullable", skip_serializing_if = "Option::is_none")]
    pub first_fill_at: Option<Option<f64>>,
    pub absorbed_native: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filled_before_reserved: Option<f64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub filled_unconfirmed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_amends: Option<Vec<ReservationPendingAmend>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled: Option<ReservationTerms>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_fill: Option<ReservationPriorFill>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub settled_unaccepted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub older_rest: Option<f64>,
}

/// TS: ReservationFill.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReservationFill {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleared_side: Option<OrderSide>,
    /// The venue's id of its order: an answer that names it later proves whose fill it is (TEAL-1150).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    pub signed_native: f64,
    pub price: f64,
    pub heard_at: f64,
}

/// TS: ReservationFillJournal. `baseline` is required and nullable.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReservationFillJournal {
    pub account: String,
    pub symbol: String,
    pub leg: ReservationLeg,
    #[serde(default)]
    pub baseline: Option<f64>,
    pub baseline_at: f64,
    pub fills: Vec<ReservationFill>,
    /// Unowned fills a venue read proved the position holds while an answer was pending. They count
    /// nowhere; an answer that names their order credits them to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed_fills: Option<Vec<ReservationFill>>,
    /// Opened beside a send, before any fill (`open_fill_journal`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub early: bool,
}

/// TS: EnforcedRiskReservations.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reservations {
    pub sends: Vec<Reservation>,
    pub journals: Vec<ReservationFillJournal>,
}

/// TS: NO_RESERVATIONS.
pub fn no_reservations() -> Reservations {
    Reservations::default()
}

/// TS: ReservationLegPositions. Null and omitted both mean not loaded.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReservationLegPositions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short: Option<f64>,
}

impl ReservationLegPositions {
    pub fn get(&self, leg: ReservationLeg) -> Option<f64> {
        match leg {
            ReservationLeg::Net => self.net,
            ReservationLeg::Long => self.long,
            ReservationLeg::Short => self.short,
        }
    }
}

/// `EnforcedRiskReservationError.code`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReservationErrorCode {
    AlreadyReserved,
    HedgeCloser,
    NotReserved,
}

/// TS: EnforcedRiskReservationError. A reservation the ledger refuses to write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReservationError {
    pub code: ReservationErrorCode,
    pub message: String,
}

impl fmt::Display for ReservationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ReservationError {}

/// TS: NewReservation (`Omit<EnforcedRiskReservation, …> & { venueOrderIds? }`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewReservation {
    pub price: f64,
    pub native_size: f64,
    pub market_filled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<f64>,
    pub send_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub venue_order_ids: Option<Vec<String>>,
    pub client_ids: Vec<String>,
    pub account: String,
    pub symbol: String,
    pub side: OrderSide,
    pub leg: ReservationLeg,
    #[serde(default, with = "nullable", skip_serializing_if = "Option::is_none")]
    pub bracket_stop: Option<Option<f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_brackets: Option<Vec<f64>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bracket_unread: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_bracket: Option<ConfirmedBracket>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub close_only: bool,
}

/// `ReservationAck.confirmedBracket` (`EnforcedRiskEntryStopReplacement & { stop }`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfirmedReplacement {
    pub scope: EntryStopReplacementScope,
    pub replaces_previous: bool,
    pub stop: f64,
}

/// TS: ReservationAck.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReservationAck {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub venue_order_ids: Option<Vec<String>>,
    pub read_after: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_bracket: Option<ConfirmedReplacement>,
}

/// TS: ReservationAmend (`Omit<ReservationTerms, 'nativeSize' | 'amended'>` and the amend's facts).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReservationAmend {
    pub price: f64,
    pub market_filled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<f64>,
    pub amend_id: String,
    pub venue_order_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_order_id: Option<String>,
    pub account: String,
    pub symbol: String,
    pub side: OrderSide,
    pub leg: ReservationLeg,
    pub native_filled: f64,
    pub native_remaining: f64,
    #[serde(default, with = "nullable", skip_serializing_if = "Option::is_none")]
    pub bracket_stop: Option<Option<f64>>,
}

/// `reserveRestingEntries`'s options.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestingOptions {
    pub at: f64,
    pub hedged: bool,
}

/// TS: ReservationFillEvent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReservationFillEvent {
    pub account: String,
    pub symbol: String,
    pub leg: ReservationLeg,
    pub side: OrderSide,
    pub native_size: f64,
    pub price: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_order_id: Option<String>,
    pub heard_at: f64,
}

/// One order of a venue read (`Pick<Order, 'id' | 'status' | 'side'> & Partial<Pick<Order, …>>`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VenueReadOrder {
    pub id: String,
    pub status: OrderStatus,
    pub side: OrderSide,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_order_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reduce_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close: Option<bool>,
    /// `Object.hasOwn(order, 'stopLoss')` is read: `Some(None)` is a present `null`.
    #[serde(default, with = "nullable", skip_serializing_if = "Option::is_none")]
    pub stop_loss: Option<Option<f64>>,
}

/// TS: ReservationVenueRead.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReservationVenueRead {
    pub issued_at: f64,
    pub orders: Vec<VenueReadOrder>,
    pub positions: ReservationLegPositions,
}

/// TS: OrderIds (`{ id?, clientOrderId? }`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct OrderIds<'a> {
    pub(crate) id: Option<&'a str>,
    pub(crate) client_order_id: Option<&'a str>,
}

/// TS: Trade (`{ account, symbol }`): what `onTrade` matches.
pub(crate) trait OnTrade {
    fn trade_account(&self) -> &str;
    fn trade_symbol(&self) -> &str;
}

/// TS: TradeLeg: what `onLeg` matches.
pub(crate) trait OnLeg: OnTrade {
    fn trade_leg(&self) -> ReservationLeg;
}

macro_rules! trade_leg_of {
    ($($ty:ty),*) => {$(
        impl OnTrade for $ty {
            fn trade_account(&self) -> &str {
                &self.account
            }
            fn trade_symbol(&self) -> &str {
                &self.symbol
            }
        }
        impl OnLeg for $ty {
            fn trade_leg(&self) -> ReservationLeg {
                self.leg
            }
        }
    )*};
}

trade_leg_of!(
    Reservation,
    ReservationFillJournal,
    ReservationFillEvent,
    ReservationBaseline,
    ReservationAmend
);

/// `pricedAt`'s result: the working-entry fields a layer is walked at.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PricedAt {
    pub(crate) price: f64,
    pub(crate) market_filled: bool,
    pub(crate) trigger: Option<f64>,
    pub(crate) worst_fill: Option<ReservationPriorFill>,
}

/// `unheardRange`'s result.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct UnheardRange {
    pub(crate) min: f64,
    pub(crate) max: f64,
}

/// Beyond this many fills in one journal, subsets are not enumerated: only a whole side's fills are proven.
pub(crate) const MAX_JOURNAL_FILLS: usize = 14;

/// Statuses a venue read shows an order live in.
pub(crate) const LIVE_AT_VENUE: [OrderStatus; 4] = [
    OrderStatus::Open,
    OrderStatus::Creating,
    OrderStatus::Updating,
    OrderStatus::Canceling,
];

/// TS: onTrade, uncurried.
pub(crate) fn on_trade(account: &str, symbol: &str, item: &dyn OnTrade) -> bool {
    item.trade_account() == account && item.trade_symbol() == symbol
}

/// TS: onLeg, uncurried (`onLeg(key)(item)`).
pub(crate) fn on_leg(key: &dyn OnLeg, item: &dyn OnLeg) -> bool {
    on_trade(key.trade_account(), key.trade_symbol(), item) && item.trade_leg() == key.trade_leg()
}

/// TS: validPrice (reservations' own: positive and finite).
pub(crate) fn valid_price(price: Option<f64>) -> bool {
    price.is_some_and(|price| price.is_finite() && price > 0.0)
}

/// TS: validSize (finite and not negative).
pub(crate) fn valid_size(size: f64) -> bool {
    size.is_finite() && size >= 0.0
}

/// TS: knownPosition.
pub(crate) fn known_position(at: Option<f64>) -> bool {
    at.is_some_and(f64::is_finite)
}

/// TS: isOrderOf. Its order, by venue id or by the client id the host minted.
pub(crate) fn is_order_of(r: &Reservation, ids: OrderIds<'_>) -> bool {
    ids.id
        .is_some_and(|id| r.venue_order_ids.iter().any(|v| v == id))
        || ids
            .client_order_id
            .is_some_and(|id| r.client_ids.iter().any(|c| c == id))
}

pub(crate) fn ids_of_order(order: &Order) -> OrderIds<'_> {
    OrderIds {
        id: Some(&order.id),
        client_order_id: order.client_order_id.as_deref(),
    }
}

fn ids_of_read(order: &VenueReadOrder) -> OrderIds<'_> {
    OrderIds {
        id: Some(&order.id),
        client_order_id: order.client_order_id.as_deref(),
    }
}

/// TS: ownFills.
pub(crate) fn own_fills(state: &Reservations, send_id: &str) -> Vec<ReservationFill> {
    state
        .journals
        .iter()
        .flat_map(|journal| {
            journal
                .fills
                .iter()
                .filter(|fill| fill.send_id.as_deref() == Some(send_id))
        })
        .cloned()
        .collect()
}

/// TS: sumAbs.
pub(crate) fn sum_abs(fills: &[ReservationFill]) -> f64 {
    fills
        .iter()
        .fold(0.0, |total, fill| total + fill.signed_native.abs())
}

/// TS: near. Float noise relative to the magnitudes compared.
pub(crate) fn near(a: f64, b: f64, scale: f64) -> bool {
    (a - b).abs() <= 1e-9 * math_max(1.0, scale)
}

/// TS: noise. Float noise relative to a size alone.
pub(crate) fn noise(size: f64) -> f64 {
    1e-9 * size.abs()
}

/// TS: signedMove.
pub(crate) fn signed_move(leg: ReservationLeg, side: OrderSide, size: f64) -> f64 {
    if (leg == ReservationLeg::Short) == (side == OrderSide::Sell) {
        size
    } else {
        -size
    }
}

/// TS: sideOfMove. The side whose order makes this move in the leg.
pub(crate) fn side_of_move(leg: ReservationLeg, signed: f64) -> OrderSide {
    if (leg == ReservationLeg::Short) == (signed > 0.0) {
        OrderSide::Sell
    } else {
        OrderSide::Buy
    }
}

/// TS: closesLeg. Hedge mode: a buy opens only the long leg, a sell only the short one.
pub(crate) fn closes_leg(side: OrderSide, leg: ReservationLeg) -> bool {
    leg != ReservationLeg::Net && ((leg == ReservationLeg::Long) != (side == OrderSide::Buy))
}

/// TS: union. `ids` then the defined `more`, each once, in first-seen order.
pub(crate) fn union(ids: &[String], more: &[Option<String>]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids.iter().chain(more.iter().flatten()) {
        if !out.contains(id) {
            out.push(id.clone());
        }
    }
    out
}

/// TS: unsizedClose.
pub(crate) fn unsized_close(r: &Reservation) -> bool {
    r.close_only && !(r.terms.native_size.is_finite() && r.terms.native_size > 0.0)
}

/// TS: unconfirmedFilled.
pub(crate) fn unconfirmed_filled(r: &Reservation) -> f64 {
    if r.filled_unconfirmed {
        r.filled_before_reserved.unwrap_or(0.0)
    } else {
        0.0
    }
}

/// TS: unexplained. What a held send may still fill that no heard fill explains.
pub(crate) fn unexplained(state: &Reservations, r: &Reservation) -> f64 {
    r.terms.native_size + unconfirmed_filled(r)
        - r.absorbed_native
        - sum_abs(&own_fills(state, &r.send_id))
}

/// TS: fillOf. Where a set of terms fills at its worst.
pub(crate) fn fill_of(side: OrderSide, terms: &ReservationTerms) -> ReservationPriorFill {
    ReservationPriorFill {
        price: match terms.trigger {
            Some(trigger) if terms.market_filled => worse_price(side, trigger, terms.price),
            _ => terms.price,
        },
        market_filled: terms.market_filled,
    }
}

/// TS: worsePrice. A buy fills worse higher, a sell lower.
pub(crate) fn worse_price(side: OrderSide, a: f64, b: f64) -> f64 {
    if side == OrderSide::Buy {
        math_max(a, b)
    } else {
        math_min(a, b)
    }
}

/// TS: widerBracket (`number | null | undefined` each: `None` undefined, `Some(None)` null).
pub(crate) fn wider_bracket(
    side: OrderSide,
    current: Option<Option<f64>>,
    next: Option<Option<f64>>,
) -> Option<Option<f64>> {
    if current == Some(None) || next == Some(None) {
        return Some(None);
    }
    match (current.flatten(), next.flatten()) {
        (Some(c), Some(n)) if valid_price(Some(c)) && valid_price(Some(n)) => {
            Some(Some(if side == OrderSide::Buy {
                math_min(c, n)
            } else {
                math_max(c, n)
            }))
        }
        _ => current,
    }
}

/// TS: bracketUnreadOf. A removal over a bracket nobody read leaves it possible.
pub(crate) fn bracket_unread_of(holder: &Reservation, stop: Option<Option<f64>>) -> bool {
    holder.bracket_unread
        || (stop == Some(None)
            && holder.bracket_stop != Some(None)
            && !valid_price(holder.bracket_stop.flatten()))
}

/// TS: knownBracketsOf. The readable brackets among those given, each once, first-seen order.
pub(crate) fn known_brackets_of(brackets: &[Option<Option<f64>>]) -> Vec<f64> {
    let mut out: Vec<f64> = Vec::new();
    for stop in brackets.iter().filter_map(|stop| stop.flatten()) {
        if valid_price(Some(stop)) && !out.contains(&stop) {
            out.push(stop);
        }
    }
    out
}

/// TS: worseFill.
pub(crate) fn worse_fill(
    side: OrderSide,
    a: Option<&ReservationPriorFill>,
    b: &ReservationPriorFill,
) -> ReservationPriorFill {
    match a {
        Some(a) => ReservationPriorFill {
            price: worse_price(side, a.price, b.price),
            market_filled: a.market_filled || b.market_filled,
        },
        None => b.clone(),
    }
}

/// TS: restOf. Where the walk reaches a set of terms resting on the loss side.
pub(crate) fn rest_of(side: OrderSide, terms: &ReservationTerms) -> f64 {
    let buy = side == OrderSide::Buy;
    match terms.trigger {
        None if terms.market_filled => {
            if buy {
                f64::INFINITY
            } else {
                f64::NEG_INFINITY
            }
        }
        None => terms.price,
        Some(trigger) if terms.market_filled => trigger,
        Some(trigger) if buy => math_min(trigger, terms.price),
        Some(trigger) => math_max(trigger, terms.price),
    }
}

/// TS: laterRest. The later of two places on the walk.
pub(crate) fn later_rest(side: OrderSide, a: Option<f64>, b: f64) -> f64 {
    match a {
        None => b,
        Some(a) if side == OrderSide::Buy => math_min(a, b),
        Some(a) => math_max(a, b),
    }
}

/// TS: noWorse. `a` fills no worse than `b`.
pub(crate) fn no_worse(
    side: OrderSide,
    a: &ReservationPriorFill,
    b: &ReservationPriorFill,
) -> bool {
    worse_price(side, a.price, b.price) == b.price && (!a.market_filled || b.market_filled)
}

/// TS: pricedAt. A layer's terms for lots it cannot attribute to its row.
pub(crate) fn priced_at(
    side: OrderSide,
    layer: &ReservationTerms,
    prior: Option<&ReservationPriorFill>,
) -> PricedAt {
    PricedAt {
        price: layer.price,
        market_filled: layer.market_filled,
        trigger: layer.trigger,
        worst_fill: prior
            .filter(|prior| !no_worse(side, prior, &fill_of(side, layer)))
            .cloned(),
    }
}

/// TS: termsOf.
pub(crate) fn terms_of(terms: &ReservationTerms) -> ReservationTerms {
    terms.clone()
}

/// TS: idTaken.
pub(crate) fn id_taken(state: &Reservations, id: &str) -> bool {
    state.sends.iter().any(|r| {
        r.send_id == id
            || r.pending_amends
                .as_ref()
                .is_some_and(|pending| pending.iter().any(|a| a.amend_id == id))
            || r.late_confirmable
                .as_ref()
                .is_some_and(|late| late.amend_id == id)
    })
}

fn side_text(side: OrderSide) -> &'static str {
    match side {
        OrderSide::Buy => "buy",
        OrderSide::Sell => "sell",
    }
}

fn leg_text(leg: ReservationLeg) -> &'static str {
    match leg {
        ReservationLeg::Net => "net",
        ReservationLeg::Long => "long",
        ReservationLeg::Short => "short",
    }
}

fn refused(code: ReservationErrorCode, message: String) -> ReservationError {
    ReservationError { code, message }
}

/// TS: assertOpening. Throws (`Err`) `hedgeCloser` for a hedge send that closes its leg.
pub(crate) fn assert_opening(
    id: &str,
    side: OrderSide,
    leg: ReservationLeg,
) -> Result<(), ReservationError> {
    if closes_leg(side, leg) {
        return Err(refused(
            ReservationErrorCode::HedgeCloser,
            format!(
                "enforced risk: {id} {}s on the {} leg, which closes it; only openings reserve",
                side_text(side),
                leg_text(leg)
            ),
        ));
    }
    Ok(())
}

/// TS: replaceSend. The send at `index` (TS: `r`, by identity) replaced by `next`.
pub(crate) fn replace_send(state: &Reservations, index: usize, next: Reservation) -> Reservations {
    let mut out = state.clone();
    out.sends[index] = next;
    out
}

/// TS: settledTerms. The terms its order holds with no pending amend applied.
pub(crate) fn settled_terms(r: &Reservation) -> ReservationTerms {
    match (&r.pending_amends, &r.settled) {
        (Some(_), Some(settled)) => settled.clone(),
        _ => terms_of(&r.terms),
    }
}

/// TS: layersOf. Every set of terms its order may rest at, oldest first.
pub(crate) fn layers_of(r: &Reservation) -> Vec<ReservationTerms> {
    match &r.pending_amends {
        Some(pending) => std::iter::once(settled_terms(r))
            .chain(pending.iter().map(|a| a.terms.clone()))
            .collect(),
        None => vec![terms_of(&r.terms)],
    }
}

/// TS: worstFillOf (reservations').
pub(crate) fn worst_fill_of(r: &Reservation) -> Option<ReservationPriorFill> {
    layers_of(r)
        .iter()
        .fold(r.prior_fill.clone(), |worst, layer| {
            Some(worse_fill(r.side, worst.as_ref(), &fill_of(r.side, layer)))
        })
}

/// TS: withTerms. Its terms from its settled terms and pending amends.
pub(crate) fn with_terms(
    r: &Reservation,
    settled: &ReservationTerms,
    pending: &[ReservationPendingAmend],
) -> Reservation {
    let mut next = r.clone();
    next.pending_amends = None;
    next.settled = None;
    let Some(newest) = pending.last() else {
        next.terms = terms_of(settled);
        return next;
    };
    let native_size = math_max_of(
        std::iter::once(settled.native_size).chain(pending.iter().map(|a| a.terms.native_size)),
    );
    next.terms = ReservationTerms {
        native_size,
        ..terms_of(&newest.terms)
    };
    next.pending_amends = Some(pending.to_vec());
    next.settled = Some(settled.clone());
    next
}

/// TS: withoutSends. `gone` is the TS set of send ids. TS default: `countFills` false.
pub(crate) fn without_sends(
    state: &Reservations,
    gone: &[String],
    count_fills: bool,
) -> Reservations {
    if gone.is_empty() {
        return state.clone();
    }
    let is_gone = |id: &str| gone.iter().any(|g| g == id);
    // a `Map` built from the sends: a repeated id keeps its last side
    let side_of = |id: &str| {
        state
            .sends
            .iter()
            .rev()
            .find(|r| r.send_id == id)
            .map(|r| r.side)
    };
    let unowned = |fill: &ReservationFill| -> ReservationFill {
        let Some(send_id) = fill.send_id.as_deref().filter(|id| is_gone(id)) else {
            return fill.clone();
        };
        let side = side_of(send_id);
        let mut rest = fill.clone();
        rest.send_id = None;
        if count_fills && side.is_some() {
            rest.cleared_side = side;
        }
        rest
    };
    drop_settled_journals(Reservations {
        sends: state
            .sends
            .iter()
            .filter(|r| !is_gone(&r.send_id))
            .cloned()
            .collect(),
        journals: state
            .journals
            .iter()
            .map(|journal| ReservationFillJournal {
                fills: journal.fills.iter().map(unowned).collect(),
                ..journal.clone()
            })
            .collect(),
    })
}

/// TS: dropSettledJournals.
pub(crate) fn drop_settled_journals(state: Reservations) -> Reservations {
    let journals: Vec<ReservationFillJournal> = state
        .journals
        .iter()
        .filter(|journal| {
            if !journal.fills.is_empty() || journal.baseline.is_none() {
                return true;
            }
            let mut held = state
                .sends
                .iter()
                .filter(|r| on_leg(*journal, *r))
                .peekable();
            // an early journal goes once every send left on its leg rests unfilled: the next fill starts one
            held.peek().is_some() && !(journal.early && held.all(|r| r.rests_unfilled))
        })
        .cloned()
        .collect();
    if journals.len() == state.journals.len() {
        state
    } else {
        Reservations {
            sends: state.sends,
            journals,
        }
    }
}

/// TS: releaseAbsorbed. Fully filled and every fill absorbed.
pub(crate) fn release_absorbed(state: Reservations) -> Reservations {
    let done: Vec<String> = state
        .sends
        .iter()
        .filter(|r| {
            own_fills(&state, &r.send_id).is_empty()
                // an unsized close may still be closing: only rule 1, 4 or 5 releases it
                && r.terms.native_size > 0.0
                && r.absorbed_native > 0.0
                && r.terms.native_size - r.absorbed_native <= noise(r.terms.native_size)
                && r.pending_amends.is_none()
                && !r.filled_unconfirmed
        })
        .map(|r| r.send_id.clone())
        .collect();
    without_sends(&state, &done, false)
}

/// TS: reserveSend. Admission, in the same synchronous step as the admitting `enforceOpeningRisk`.
pub fn reserve_send(
    state: &Reservations,
    send: &NewReservation,
) -> Result<Reservations, ReservationError> {
    if id_taken(state, &send.send_id) {
        return Err(refused(
            ReservationErrorCode::AlreadyReserved,
            format!("enforced risk: send {} is already reserved", send.send_id),
        ));
    }
    // a reduce-only close opens nothing, so whatever leg it names it never blocks the close (R3)
    if !send.close_only {
        assert_opening(&send.send_id, send.side, send.leg)?;
    }
    let mut out = state.clone();
    out.sends.push(Reservation {
        terms: ReservationTerms {
            price: send.price,
            native_size: send.native_size,
            market_filled: send.market_filled,
            trigger: send.trigger,
            amended: false,
        },
        send_id: send.send_id.clone(),
        venue_order_ids: send.venue_order_ids.clone().unwrap_or_default(),
        client_ids: send.client_ids.clone(),
        account: send.account.clone(),
        symbol: send.symbol.clone(),
        side: send.side,
        leg: send.leg,
        bracket_stop: send.bracket_stop,
        known_brackets: send.known_brackets.clone(),
        bracket_unread: send.bracket_unread,
        confirmed_bracket: send.confirmed_bracket.clone(),
        late_confirmable: None,
        close_only: send.close_only,
        read_after: None,
        rests_unfilled: false,
        first_fill_at: None,
        absorbed_native: 0.0,
        filled_before_reserved: None,
        filled_unconfirmed: false,
        pending_amends: None,
        settled: None,
        prior_fill: None,
        settled_unaccepted: false,
        older_rest: None,
    });
    Ok(out)
}

/// TS: ReservationBaseline. `position`: `number | null`, null when it is not known.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReservationBaseline {
    pub account: String,
    pub symbol: String,
    pub leg: ReservationLeg,
    #[serde(default)]
    pub position: Option<f64>,
    pub at: f64,
}

/// TS: openFillJournal. Starts a send's leg journal from the position it was reserved at, beside its
/// `reserve_send`, so a frame that beats its fill is not taken for the position before it (TEAL-1150).
pub fn open_fill_journal(state: &Reservations, start: &ReservationBaseline) -> Reservations {
    let mut out = state.clone();
    if known_position(start.position)
        && !state.journals.iter().any(|journal| on_leg(start, journal))
    {
        out.journals.push(ReservationFillJournal {
            account: start.account.clone(),
            symbol: start.symbol.clone(),
            leg: start.leg,
            baseline: start.position,
            baseline_at: start.at,
            fills: Vec::new(),
            landed_fills: None,
            early: true,
        });
    }
    out
}

/// TS: fillsAtOnce. Only a market order with no trigger is over once sent: any other may rest.
fn fills_at_once(terms: &ReservationTerms) -> bool {
    terms.market_filled && terms.trigger.is_none()
}

/// TS: restingUnfilled. The send at `index` was answered, or a row shows it, and nothing says it filled: unless it
/// fills at once or a fill of it was heard, its fills are judged from its first one, as if no journal had been opened.
fn resting_unfilled(state: Reservations, index: usize) -> Reservations {
    let r = &state.sends[index];
    if r.rests_unfilled || r.first_fill_at.is_some() || fills_at_once(&settled_terms(r)) {
        return state;
    }
    if r.absorbed_native > 0.0 || !own_fills(&state, &r.send_id).is_empty() {
        return state;
    }
    let mut out = state;
    out.sends[index].rests_unfilled = true;
    drop_settled_journals(out)
}

/// TS: awaitsAnswer. An answer still to come may name an order whose fills were already heard.
fn awaits_answer(r: &Reservation) -> bool {
    r.read_after.is_none() || r.pending_amends.is_some()
}

fn leg_awaits_answer(sends: &[Reservation], journal: &ReservationFillJournal) -> bool {
    sends.iter().any(|r| on_leg(journal, r) && awaits_answer(r))
}

/// TS: withoutStaleLanded.
fn without_stale_landed(mut state: Reservations) -> Reservations {
    for journal in &mut state.journals {
        if journal.landed_fills.is_some() && !leg_awaits_answer(&state.sends, journal) {
            journal.landed_fills = None;
        }
    }
    state
}

/// TS: learnVenueIds. Binds venue ids to the send at `index` and claims the fills heard under them before it
/// held them (TEAL-1150). Only an exact venue id on its own leg and side proves a fill is its own, never size,
/// price or timing: a wrong claim would put the stop past the max loss, a missed one only nearer.
fn learn_venue_ids(state: &Reservations, index: usize, ids: &[String]) -> Reservations {
    let r = &state.sends[index];
    let learned: Vec<&String> = ids
        .iter()
        .filter(|id| !r.venue_order_ids.contains(id))
        .collect();
    if learned.is_empty() {
        return state.clone();
    }
    let is_own = |fill: &ReservationFill| {
        fill.send_id.is_none()
            && fill
                .order_id
                .as_ref()
                .is_some_and(|id| learned.contains(&id))
            && side_of_move(r.leg, fill.signed_native) == r.side
    };
    let mut out = state.clone();
    let mut landed = 0.0;
    for journal in out
        .journals
        .iter_mut()
        .filter(|journal| on_leg(r, *journal))
    {
        for fill in journal.fills.iter_mut().filter(|fill| is_own(fill)) {
            fill.cleared_side = None;
            fill.send_id = Some(r.send_id.clone());
        }
        if let Some(fills) = journal.landed_fills.take() {
            let (own, rest): (Vec<_>, Vec<_>) = fills.into_iter().partition(|fill| is_own(fill));
            landed += sum_abs(&own);
            journal.landed_fills = Some(rest);
        }
    }
    let more: Vec<Option<String>> = ids.iter().cloned().map(Some).collect();
    out.sends[index] = Reservation {
        venue_order_ids: union(&r.venue_order_ids, &more),
        absorbed_native: r.absorbed_native + landed,
        ..r.clone()
    };
    out
}

/// TS: amendHolder. The index of the send holding that pending amend.
pub(crate) fn amend_holder(state: &Reservations, amend_id: &str) -> Option<usize> {
    state.sends.iter().position(|r| {
        r.pending_amends
            .as_ref()
            .is_some_and(|pending| pending.iter().any(|a| a.amend_id == amend_id))
    })
}

fn late_holder(state: &Reservations, amend_id: &str) -> Option<usize> {
    state.sends.iter().position(|r| {
        r.late_confirmable
            .as_ref()
            .is_some_and(|late| late.amend_id == amend_id)
    })
}

/// The ack's venue ids bound and its `readAfter` taken, as `acknowledgeSend` and `confirmLate` both do.
fn answered_by(holder: &Reservation, ack: &ReservationAck) -> Reservation {
    let more: Vec<Option<String>> = ack
        .venue_order_ids
        .iter()
        .flatten()
        .cloned()
        .map(Some)
        .collect();
    Reservation {
        venue_order_ids: union(&holder.venue_order_ids, &more),
        read_after: Some(math_max(
            holder.read_after.unwrap_or(f64::NEG_INFINITY),
            ack.read_after,
        )),
        ..holder.clone()
    }
}

/// TS: acknowledgeSend. A send or an amend was answered or timed out. Its fills heard before the answer named its
/// order become its own; the host then runs `absorb_fills`, since no later frame need come to release them.
pub fn acknowledge_send(state: &Reservations, id: &str, ack: &ReservationAck) -> Reservations {
    let Some(index) = amend_holder(state, id)
        .or_else(|| state.sends.iter().position(|r| r.send_id == id))
        .or_else(|| late_holder(state, id))
    else {
        return state.clone();
    };
    let learned = learn_venue_ids(state, index, ack.venue_order_ids.as_deref().unwrap_or(&[]));
    let credited = learned.sends[index].absorbed_native != state.sends[index].absorbed_native;
    let settled = resting_unfilled(
        without_stale_landed(settle_answer(&learned, id, ack)),
        index,
    );
    if credited {
        release_absorbed(settled)
    } else {
        settled
    }
}

/// TS: settleAnswer.
fn settle_answer(state: &Reservations, id: &str, ack: &ReservationAck) -> Reservations {
    let Some(index) =
        amend_holder(state, id).or_else(|| state.sends.iter().position(|r| r.send_id == id))
    else {
        return match late_holder(state, id) {
            Some(late) => replace_send(state, late, confirm_late(&state.sends[late], ack)),
            None => state.clone(),
        };
    };
    let holder = &state.sends[index];
    let side = holder.side;
    let answered = answered_by(holder, ack);
    let pending: &[ReservationPendingAmend] = holder.pending_amends.as_deref().unwrap_or(&[]);
    let Some(at) = pending.iter().position(|a| a.amend_id == id) else {
        return replace_send(state, index, answered);
    };
    let accepted = ack.accepted == Some(true);
    let settled_now = &pending[..=at];
    let before = settled_terms(holder);
    let settled = ReservationTerms {
        native_size: if accepted {
            pending[at].terms.native_size
        } else {
            math_max_of(
                std::iter::once(before.native_size)
                    .chain(settled_now.iter().map(|a| a.terms.native_size)),
            )
        },
        ..pending[at].terms.clone()
    };
    let older: Vec<&ReservationTerms> = std::iter::once(&before)
        .chain(pending[..at].iter().map(|a| &a.terms))
        .collect();
    let prior_fill = older
        .iter()
        .fold(holder.prior_fill.clone(), |worst, terms| {
            Some(worse_fill(side, worst.as_ref(), &fill_of(side, terms)))
        });
    let mut applied = Reservation {
        settled_unaccepted: false,
        older_rest: None,
        ..answered
    };
    // not accepted, the order may still rest at any terms since the last accepted answer
    let older_rest = older.iter().fold(
        if holder.settled_unaccepted {
            holder.older_rest
        } else {
            None
        },
        |later, terms| Some(later_rest(side, later, rest_of(side, terms))),
    );
    if !accepted {
        applied.settled_unaccepted = true;
        if older_rest.is_some() {
            applied.older_rest = older_rest;
        }
    }
    // a bracket an answered amend set stays beside the older one: lots it filled before may still carry that
    let resolves_unknown = !valid_price(holder.bracket_stop.flatten())
        || holder.bracket_unread
        || holder.confirmed_bracket.is_some();
    let confirmed_stop = ack
        .confirmed_bracket
        .as_ref()
        .filter(|confirmed| {
            resolves_unknown
                && accepted
                && confirmed.scope == EntryStopReplacementScope::Order
                && confirmed.replaces_previous
                && valid_price(Some(confirmed.stop))
                && pending[at].bracket_stop == Some(Some(confirmed.stop))
        })
        .map(|confirmed| confirmed.stop);
    let mut brackets: Vec<Option<Option<f64>>> = holder
        .known_brackets
        .iter()
        .flatten()
        .map(|stop| Some(Some(*stop)))
        .collect();
    brackets.push(holder.bracket_stop);
    brackets.extend(settled_now.iter().map(|a| a.bracket_stop));
    let known_brackets = known_brackets_of(&brackets);
    // the newest stop amend settled here: answered later, its own accepted confirmation still counts
    let last_stop_amend = settled_now.iter().rposition(|a| a.bracket_stop.is_some());
    let late_confirmable = match (confirmed_stop, last_stop_amend) {
        (Some(_), _) => None,
        (None, None) => holder.late_confirmable.clone(),
        (None, Some(i)) => {
            let stop_amend = &pending[i];
            match stop_amend.bracket_stop.flatten() {
                Some(stop) if i < at && resolves_unknown && valid_price(Some(stop)) => {
                    Some(LateConfirmable {
                        amend_id: stop_amend.amend_id.clone(),
                        stop,
                    })
                }
                _ => None,
            }
        }
    };
    let bracket_stop = match confirmed_stop {
        Some(confirmed) => Some(Some(farthest_of(side, &known_brackets, confirmed))),
        None => settled_now.iter().fold(holder.bracket_stop, |wide, a| {
            wider_bracket(side, wide, a.bracket_stop)
        }),
    };
    let mut bracketed = applied;
    bracketed.late_confirmable = late_confirmable;
    if confirmed_stop.is_some() {
        bracketed.bracket_unread = false;
    }
    if bracket_stop.is_some() {
        bracketed.bracket_stop = bracket_stop;
    }
    if let Some(stop) = confirmed_stop {
        bracketed.confirmed_bracket = Some(ConfirmedBracket {
            stop,
            read_after: ack.read_after,
        });
    }
    if !known_brackets.is_empty() {
        bracketed.known_brackets = Some(known_brackets);
    }
    if confirmed_stop.is_none() && bracket_unread_of(holder, bracket_stop) {
        bracketed.bracket_unread = true;
    }
    bracketed.prior_fill = prior_fill;
    replace_send(
        state,
        index,
        with_terms(&bracketed, &settled, &pending[at + 1..]),
    )
}

/// TS: farthestOf.
pub(crate) fn farthest_of(side: OrderSide, brackets: &[f64], from: f64) -> f64 {
    brackets.iter().fold(from, |far, stop| {
        if side == OrderSide::Buy {
            math_min(far, *stop)
        } else {
            math_max(far, *stop)
        }
    })
}

/// TS: confirmLate. The answer of a stop amend a newer amend's answer already settled.
pub(crate) fn confirm_late(holder: &Reservation, ack: &ReservationAck) -> Reservation {
    let answered = Reservation {
        late_confirmable: None,
        ..answered_by(holder, ack)
    };
    let unresolved = !valid_price(holder.bracket_stop.flatten())
        || holder.bracket_unread
        || holder.confirmed_bracket.is_some();
    let (Some(late), Some(confirmed)) = (&holder.late_confirmable, &ack.confirmed_bracket) else {
        return answered;
    };
    if !unresolved
        || ack.accepted != Some(true)
        || confirmed.scope != EntryStopReplacementScope::Order
        || !confirmed.replaces_previous
        || !valid_price(Some(confirmed.stop))
        || confirmed.stop != late.stop
    {
        return answered;
    }
    let mut brackets: Vec<Option<Option<f64>>> = holder
        .known_brackets
        .iter()
        .flatten()
        .map(|stop| Some(Some(*stop)))
        .collect();
    brackets.push(holder.bracket_stop);
    brackets.push(Some(Some(confirmed.stop)));
    let known_brackets = known_brackets_of(&brackets);
    Reservation {
        bracket_unread: false,
        bracket_stop: Some(Some(farthest_of(
            holder.side,
            &known_brackets,
            confirmed.stop,
        ))),
        confirmed_bracket: Some(ConfirmedBracket {
            stop: confirmed.stop,
            read_after: ack.read_after,
        }),
        known_brackets: Some(known_brackets),
        ..answered
    }
}

/// TS: releaseNotSent. Rule 1: nothing reached the venue.
pub fn release_not_sent(state: &Reservations, id: &str) -> Reservations {
    if let Some(index) = amend_holder(state, id) {
        let holder = &state.sends[index];
        let pending: Vec<ReservationPendingAmend> = holder
            .pending_amends
            .iter()
            .flatten()
            .filter(|a| a.amend_id != id)
            .cloned()
            .collect();
        return replace_send(
            state,
            index,
            with_terms(holder, &settled_terms(holder), &pending),
        );
    }
    if let Some(index) = late_holder(state, id) {
        // refused, the late answer can no longer confirm it
        let refused = Reservation {
            late_confirmable: None,
            ..state.sends[index].clone()
        };
        return replace_send(state, index, refused);
    }
    let Some(r) = state.sends.iter().find(|r| r.send_id == id) else {
        return state.clone();
    };
    if r.absorbed_native > 0.0 || !own_fills(state, id).is_empty() {
        return state.clone();
    }
    without_sends(state, &[id.to_string()], false)
}

/// TS: mayHaveFilledUnheard.
pub(crate) fn may_have_filled_unheard(state: &Reservations, r: &Reservation) -> bool {
    unsized_close(r) || unexplained(state, r) > noise(r.terms.native_size)
}

/// TS: blindLeg. A released send's unheard fills may sit in the position.
pub(crate) fn blind_leg(state: &Reservations, leg: &dyn OnLeg, at: f64) -> Reservations {
    let mut out = state.clone();
    if !state.journals.iter().any(|journal| on_leg(leg, journal)) {
        out.journals.push(ReservationFillJournal {
            account: leg.trade_account().to_string(),
            symbol: leg.trade_symbol().to_string(),
            leg: leg.trade_leg(),
            baseline: None,
            baseline_at: at,
            fills: Vec::new(),
            landed_fills: None,
            early: false,
        });
        return out;
    }
    for journal in out.journals.iter_mut() {
        if on_leg(leg, journal) {
            journal.baseline = None;
            journal.baseline_at = math_max(journal.baseline_at, at);
        }
    }
    out
}

/// TS: clearReservation. Rule 5: the trader checked the venue at `at` and cleared it.
pub fn clear_reservation(state: &Reservations, send_id: &str, at: f64) -> Reservations {
    let Some(r) = state.sends.iter().find(|r| r.send_id == send_id) else {
        return state.clone();
    };
    let cleared = without_sends(state, &[send_id.to_string()], true);
    if !may_have_filled_unheard(state, r) {
        return cleared;
    }
    let counted = |fill: &ReservationFill| -> ReservationFill {
        if fill.send_id.is_none()
            && fill.cleared_side.is_none()
            && side_of_move(r.leg, fill.signed_native) == r.side
        {
            ReservationFill {
                cleared_side: Some(r.side),
                ..fill.clone()
            }
        } else {
            fill.clone()
        }
    };
    // heard at `at`, so the read that resyncs the leg finds it in its positions and drops it
    let unheard = ReservationFill {
        send_id: None,
        cleared_side: Some(r.side),
        order_id: None,
        signed_native: signed_move(r.leg, r.side, unexplained(state, r)),
        price: worst_fill_of(r)
            .unwrap_or_else(|| fill_of(r.side, &r.terms))
            .price,
        heard_at: at,
    };
    let mut counting = cleared;
    for journal in counting.journals.iter_mut() {
        if on_leg(r, journal) {
            journal.fills = journal.fills.iter().map(counted).collect();
        }
    }
    let mut blind = blind_leg(&counting, r, at);
    // an unsized close's unheard fills have no size to count: the blind leg absorbs nothing until the read
    if unsized_close(r) {
        return blind;
    }
    for journal in blind.journals.iter_mut() {
        if on_leg(r, journal) {
            journal.fills.push(unheard.clone());
        }
    }
    blind
}

/// TS: reserveAmend. Any amend of a resting opening order, reserved like a send.
pub fn reserve_amend(
    before: &Reservations,
    amend: &ReservationAmend,
) -> Result<Reservations, ReservationError> {
    if id_taken(before, &amend.amend_id) {
        return Err(refused(
            ReservationErrorCode::AlreadyReserved,
            format!(
                "enforced risk: amend {} is already reserved",
                amend.amend_id
            ),
        ));
    }
    assert_opening(&amend.amend_id, amend.side, amend.leg)?;
    let ids = OrderIds {
        id: Some(&amend.venue_order_id),
        client_order_id: amend.client_order_id.as_deref(),
    };
    let holds = |r: &Reservation| on_leg(amend, r) && r.side == amend.side && is_order_of(r, ids);
    let Some(index) = before.sends.iter().position(holds) else {
        return Err(refused(
            ReservationErrorCode::NotReserved,
            format!(
                "enforced risk: amend {} is of an order no reservation holds; reserve its resting row first",
                amend.amend_id
            ),
        ));
    };
    // a row can name its order before the answer does: fills heard under that id are its own from here
    let state = &learn_venue_ids(before, index, std::slice::from_ref(&amend.venue_order_id));
    let held = &state.sends[index];
    // since it was reserved, its order has filled at least what the row shows and what was heard
    let heard = held.absorbed_native + sum_abs(&own_fills(state, &held.send_id));
    // once confirmed, its size counts what the row showed filled before it was reserved
    let shown = if valid_size(amend.native_filled) {
        math_max(0.0, amend.native_filled - unconfirmed_filled(held))
    } else {
        held.terms.native_size
    };
    let native_size = math_max(heard, shown) + amend.native_remaining;
    let mut pending = held.pending_amends.clone().unwrap_or_default();
    pending.push(ReservationPendingAmend {
        amend_id: amend.amend_id.clone(),
        terms: ReservationTerms {
            price: amend.price,
            native_size,
            market_filled: amend.market_filled,
            trigger: amend.trigger,
            amended: true,
        },
        bracket_stop: amend.bracket_stop,
    });
    let mut bound = held.clone();
    // a later stop amend may move the stop the late answer would confirm
    if amend.bracket_stop.is_some() {
        bound.late_confirmable = None;
    }
    bound.venue_order_ids = union(&held.venue_order_ids, &[Some(amend.venue_order_id.clone())]);
    bound.client_ids = union(
        &held.client_ids,
        std::slice::from_ref(&amend.client_order_id),
    );
    let amended = replace_send(
        state,
        index,
        with_terms(&bound, &settled_terms(held), &pending),
    );
    Ok(if shown > 0.0 {
        amended
    } else {
        resting_unfilled(amended, index)
    })
}

/// TS: restingSendId (`resting:${JSON.stringify([account, symbol, venueOrderId])}`).
pub fn resting_send_id(account: &str, symbol: &str, venue_order_id: &str) -> String {
    // serde_json escapes strings as `JSON.stringify` does (lowercase `\u00xx` for other controls)
    let key =
        serde_json::to_string(&[account, symbol, venue_order_id]).expect("three strings serialize");
    format!("resting:{key}")
}

/// TS: reserveRestingEntries. Reserves each resting opening order on the trade no reservation holds.
pub fn reserve_resting_entries(
    state: &Reservations,
    book: &Book,
    account: &str,
    symbol: &str,
    options: &RestingOptions,
) -> Reservations {
    reserve_rows(state, book, account, symbol, options, false)
}

/// The same for opening rows that left during a lost connection, which the host's book no longer lists. No row refuses
/// for one whose remaining size could not be read, so its send does, of a size that is not a number (TEAL-1304).
pub(crate) fn reserve_gone_entries(
    state: &Reservations,
    gone: &Book,
    account: &str,
    symbol: &str,
    options: &RestingOptions,
) -> Reservations {
    reserve_rows(state, gone, account, symbol, options, true)
}

fn reserve_rows(
    state: &Reservations,
    book: &Book,
    account: &str,
    symbol: &str,
    options: &RestingOptions,
    gone: bool,
) -> Reservations {
    let mut next = state.clone();
    for order in &book.orders {
        if order.status == OrderStatus::Creating
            || !is_working_opening_order(order, order.side, book.leg_of.as_ref())
        {
            continue;
        }
        // scoped by trade: another account or symbol can carry the same venue id
        let send_id = resting_send_id(account, symbol, &order.id);
        let holder = next
            .sends
            .iter()
            .position(|r| on_trade(account, symbol, r) && is_order_of(r, ids_of_order(order)));
        if let Some(index) = holder
            && (order.filled.is_nan() || order.filled <= 0.0)
        {
            next = resting_unfilled(next, index);
        }
        if holder.is_some() || id_taken(&next, &send_id) {
            continue;
        }
        let mut remaining = (book.native_remaining)(order);
        // an unreadable remaining refuses every opening while its row shows; one with nothing left adds nothing
        if !valid_size(remaining) || remaining == 0.0 {
            if !gone || remaining == 0.0 {
                continue;
            }
            remaining = f64::NAN;
        }
        let conditional =
            order.order_type != OrderType::Limit && order.order_type != OrderType::Market;
        let limit = if conditional {
            order
                .extra
                .as_ref()
                .and_then(|extra| extra.conditional_order_price)
        } else {
            Some(order.price)
        };
        let price = match limit {
            Some(limit) if valid_price(Some(limit)) => limit,
            _ if conditional => order.price,
            _ => match book.reference_price {
                Some(reference)
                    if order.order_type == OrderType::Market && valid_price(Some(reference)) =>
                {
                    reference
                }
                _ => order.price,
            },
        };
        // native units scale with the row's own, so the row's filled converts by its remaining
        let filled = if remaining.is_nan() {
            0.0
        } else if order.remaining > 0.0 && order.filled.is_finite() && order.filled > 0.0 {
            (remaining * order.filled) / order.remaining
        } else {
            0.0
        };
        next.sends.push(Reservation {
            terms: ReservationTerms {
                price,
                native_size: remaining,
                market_filled: order.order_type == OrderType::Market
                    || (conditional && !valid_price(limit)),
                trigger: conditional.then_some(order.price),
                amended: false,
            },
            send_id,
            venue_order_ids: vec![order.id.clone()],
            client_ids: order.client_order_id.iter().cloned().collect(),
            account: account.to_string(),
            symbol: symbol.to_string(),
            side: order.side,
            leg: if !options.hedged {
                ReservationLeg::Net
            } else if order.side == OrderSide::Buy {
                ReservationLeg::Long
            } else {
                ReservationLeg::Short
            },
            bracket_stop: order
                .stop_loss
                .filter(|stop| valid_price(Some(*stop)))
                .map(Some),
            known_brackets: None,
            bracket_unread: false,
            confirmed_bracket: None,
            late_confirmable: None,
            close_only: false,
            read_after: Some(options.at),
            rests_unfilled: false,
            first_fill_at: None,
            absorbed_native: 0.0,
            filled_before_reserved: Some(filled),
            filled_unconfirmed: filled > 0.0,
            pending_amends: None,
            settled: None,
            prior_fill: None,
            settled_unaccepted: false,
            older_rest: None,
        });
        let index = next.sends.len() - 1;
        next = resting_unfilled(next, index);
    }
    next
}

/// TS: recordFill. Journal one fill of any order on the trade. `position_before`: `number | null`.
pub fn record_fill(
    state: &Reservations,
    event: &ReservationFillEvent,
    position_before: Option<f64>,
) -> Reservations {
    let ids = OrderIds {
        id: event.order_id.as_deref(),
        client_order_id: event.client_order_id.as_deref(),
    };
    let owner_at = state
        .sends
        .iter()
        .position(|r| on_leg(event, r) && r.side == event.side && is_order_of(r, ids));
    let owner = owner_at.map(|index| &state.sends[index]);
    let at = state
        .journals
        .iter()
        .position(|journal| on_leg(event, journal));
    let journal = at.map(|index| &state.journals[index]);
    let readable = event.native_size.is_finite() && event.native_size > 0.0;
    let fill = ReservationFill {
        send_id: owner.map(|r| r.send_id.clone()),
        cleared_side: None,
        order_id: event.order_id.clone(),
        signed_native: if readable {
            signed_move(event.leg, event.side, event.native_size)
        } else {
            0.0
        },
        price: event.price,
        heard_at: event.heard_at,
    };
    let baseline = match journal {
        Some(journal) => journal.baseline,
        None if known_position(position_before) => position_before,
        None => None,
    };
    let mut fills = journal.map(|j| j.fills.clone()).unwrap_or_default();
    if readable {
        fills.push(fill);
    }
    let next = ReservationFillJournal {
        account: event.account.clone(),
        symbol: event.symbol.clone(),
        leg: event.leg,
        // an unreadable size leaves the running total unknown until a venue read
        baseline: if readable { baseline } else { None },
        baseline_at: match journal {
            Some(journal) if readable => journal.baseline_at,
            _ => math_max(
                journal.map_or(f64::NEG_INFINITY, |j| j.baseline_at),
                event.heard_at,
            ),
        },
        fills,
        landed_fills: journal.and_then(|j| j.landed_fills.clone()),
        early: journal.is_some_and(|j| j.early),
    };
    let early = next.early;
    let mut out = state.clone();
    // TS: withFirstFill. Beside an early journal a send that rested keeps its own start, else the journal's is this fill
    if let Some(index) = owner_at.filter(|index| readable && state.sends[*index].rests_unfilled) {
        out.sends[index].rests_unfilled = false;
        if early {
            out.sends[index].first_fill_at =
                Some(position_before.filter(|position| position.is_finite()));
        }
    }
    match at {
        Some(index) => out.journals[index] = next,
        None => out.journals.push(next),
    }
    out
}

/// TS: certainlyAbsorbedInFull. For a journal too long to enumerate: if every fill one way explains the move,
/// one is certain when all the others and every unheard fill together fall short.
fn certainly_absorbed_in_full(
    fills: &[ReservationFill],
    moved: f64,
    unheard: UnheardRange,
    tolerance: f64,
) -> Vec<usize> {
    let mut absorbed = Vec::new();
    for way in [1.0, -1.0] {
        let total = fills.iter().fold(0.0, |sum, fill| {
            sum + math_max(0.0, way * fill.signed_native)
        });
        let (least, most) = if way > 0.0 {
            (unheard.min, unheard.max)
        } else {
            (-unheard.max, -unheard.min)
        };
        let rest = way * moved - total;
        if rest < least - tolerance || rest > most + tolerance {
            continue;
        }
        for (i, fill) in fills.iter().enumerate() {
            let size = way * fill.signed_native;
            if size > 0.0 && total - size + most < way * moved - tolerance {
                absorbed.push(i);
            }
        }
    }
    absorbed
}

/// TS: certainlyAbsorbed. Indices of fills in every explanation of the move, in the TS `Set`'s order.
pub(crate) fn certainly_absorbed(
    fills: &[ReservationFill],
    moved: f64,
    unheard: UnheardRange,
    scale: f64,
) -> Vec<usize> {
    let n = fills.len();
    if n == 0 {
        return Vec::new();
    }
    let tolerance = noise(scale);
    if n > MAX_JOURNAL_FILLS {
        return certainly_absorbed_in_full(fills, moved, unheard, tolerance);
    }
    let mut must: u32 = (1 << n) - 1;
    let mut any = false;
    for mask in 0u32..(1 << n) {
        let mut sum = 0.0;
        for (i, fill) in fills.iter().enumerate() {
            if mask & (1 << i) != 0 {
                sum += fill.signed_native;
            }
        }
        let rest = moved - sum;
        if rest < unheard.min - tolerance || rest > unheard.max + tolerance {
            continue;
        }
        any = true;
        must &= mask;
        if must == 0 {
            break;
        }
    }
    if !any {
        return Vec::new();
    }
    (0..n).filter(|i| must & (1 << i) != 0).collect()
}

/// TS: unheardRange. `held` are indices into `state.sends`.
pub(crate) fn unheard_range(
    state: &Reservations,
    held: &[usize],
    leg: ReservationLeg,
) -> UnheardRange {
    let mut min = 0.0;
    let mut max = 0.0;
    for r in held.iter().map(|&index| &state.sends[index]) {
        if r.leg != leg {
            continue;
        }
        let size = if unsized_close(r) {
            f64::INFINITY
        } else {
            math_max(0.0, unexplained(state, r))
        };
        let move_ = signed_move(leg, r.side, size);
        if move_ < 0.0 {
            min += move_;
        } else {
            max += move_;
        }
    }
    UnheardRange { min, max }
}

/// TS `Map<string, number>` credit: summed in the order fills are met.
fn add_credit(credit: &mut Vec<(String, f64)>, send_id: &str, size: f64) {
    match credit.iter_mut().find(|(id, _)| id == send_id) {
        Some((_, total)) => *total += size,
        None => credit.push((send_id.to_string(), 0.0 + size)),
    }
}

pub(crate) fn credit_sends(sends: &[Reservation], credit: &[(String, f64)]) -> Vec<Reservation> {
    sends
        .iter()
        .map(|r| match credit.iter().find(|(id, _)| *id == r.send_id) {
            Some((_, size)) => Reservation {
                absorbed_native: r.absorbed_native + size,
                ..r.clone()
            },
            None => r.clone(),
        })
        .collect()
}

/// TS: absorbFills. Rule 3, on every store position frame.
pub fn absorb_fills(
    state: &Reservations,
    account: &str,
    symbol: &str,
    positions: &ReservationLegPositions,
) -> Reservations {
    let held: Vec<usize> = (0..state.sends.len())
        .filter(|&index| on_trade(account, symbol, &state.sends[index]))
        .collect();
    let mut credit: Vec<(String, f64)> = Vec::new();
    let mut starts: Vec<(String, f64)> = Vec::new();
    let mut changed = false;
    let mut journals: Vec<ReservationFillJournal> = Vec::with_capacity(state.journals.len());
    for journal in &state.journals {
        let (Some(now), Some(base)) = (positions.get(journal.leg), journal.baseline) else {
            journals.push(journal.clone());
            continue;
        };
        if !on_trade(account, symbol, journal) || !known_position(Some(now)) {
            journals.push(journal.clone());
            continue;
        }
        let scale = now.abs() + base.abs() + sum_abs(&journal.fills);
        let unheard = unheard_range(state, &held, journal.leg);
        let own =
            |fill: &ReservationFill, r: &Reservation| fill.send_id.as_ref() == Some(&r.send_id);
        let rested: Vec<&Reservation> = held
            .iter()
            .map(|&index| &state.sends[index])
            .filter(|r| on_leg(journal, *r) && r.first_fill_at.is_some())
            .collect();
        let mut absorbed = certainly_absorbed(&journal.fills, now - base, unheard, scale);
        absorbed.retain(|&i| !rested.iter().any(|r| own(&journal.fills[i], r)));
        // a send that rested is judged on the move since its own first fill, never on one from before it
        for r in &rested {
            let Some(start) = r.first_fill_at.flatten() else {
                continue;
            };
            let since = certainly_absorbed(&journal.fills, now - start, unheard, scale);
            absorbed.extend(since.into_iter().filter(|&i| own(&journal.fills[i], r)));
        }
        if absorbed.is_empty() {
            journals.push(journal.clone());
            continue;
        }
        changed = true;
        for r in &rested {
            let Some(start) = r.first_fill_at.flatten() else {
                continue;
            };
            // what was in the position at its first fill is no part of the move since; unsure, it is taken as after
            let before = certainly_absorbed(&journal.fills, start - base, unheard, scale);
            let after = journal
                .fills
                .iter()
                .enumerate()
                .filter(|(i, fill)| absorbed.contains(i) && (own(fill, r) || !before.contains(i)))
                .fold(0.0, |sum, (_, fill)| sum + fill.signed_native);
            starts.push((r.send_id.clone(), start + after));
        }
        let mut baseline = base;
        let mut baseline_at = journal.baseline_at;
        for &i in &absorbed {
            let fill = &journal.fills[i];
            baseline += fill.signed_native;
            baseline_at = math_max(baseline_at, fill.heard_at);
            if let Some(send_id) = &fill.send_id {
                add_credit(&mut credit, send_id, fill.signed_native.abs());
            }
        }
        journals.push(ReservationFillJournal {
            baseline: Some(baseline),
            baseline_at,
            fills: journal
                .fills
                .iter()
                .enumerate()
                .filter(|(i, _)| !absorbed.contains(i))
                .map(|(_, fill)| fill.clone())
                .collect(),
            ..journal.clone()
        });
    }
    if !changed {
        return state.clone();
    }
    let mut sends = credit_sends(&state.sends, &credit);
    for (send_id, start) in starts {
        for r in sends.iter_mut().filter(|r| r.send_id == send_id) {
            r.first_fill_at = Some(Some(start));
        }
    }
    release_absorbed(drop_settled_journals(Reservations { sends, journals }))
}

/// The journal started over from a `position` that holds every fill heard by `at`: each is credited to its send.
pub(crate) fn resync_journal(
    sends: &[Reservation],
    journal: &ReservationFillJournal,
    position: Option<f64>,
    at: f64,
    credit: &mut Vec<(String, f64)>,
) -> ReservationFillJournal {
    let (held, later): (Vec<ReservationFill>, Vec<ReservationFill>) = journal
        .fills
        .iter()
        .cloned()
        .partition(|fill| fill.heard_at <= at);
    for fill in &held {
        if let Some(send_id) = &fill.send_id {
            add_credit(credit, send_id, fill.signed_native.abs());
        }
    }
    let mut landed_fills = journal.landed_fills.clone();
    // the position holds these too, but whose they are waits for an answer still to come
    if leg_awaits_answer(sends, journal) {
        let unnamed: Vec<ReservationFill> = held
            .into_iter()
            .filter(|fill| fill.send_id.is_none() && fill.order_id.is_some())
            .collect();
        if !unnamed.is_empty() {
            landed_fills.get_or_insert_default().extend(unnamed);
        }
    }
    ReservationFillJournal {
        landed_fills,
        baseline: position,
        baseline_at: at,
        fills: later,
        ..journal.clone()
    }
}

/// TS: applyVenueRead. Rule 4, once the positions read issued after the open-orders read is in the store.
pub fn apply_venue_read(
    state: &Reservations,
    account: &str,
    symbol: &str,
    read: &ReservationVenueRead,
) -> Reservations {
    let ours = |item: &dyn OnTrade| on_trade(account, symbol, item);
    let live: Vec<&VenueReadOrder> = read
        .orders
        .iter()
        .filter(|order| LIVE_AT_VENUE.contains(&order.status))
        .collect();
    let read_from = |r: &Reservation| r.read_after.is_some_and(|after| read.issued_at >= after);
    let gone: Vec<String> = state
        .sends
        .iter()
        .filter(|r| {
            ours(*r)
                && read_from(r)
                && r.pending_amends.is_none()
                && known_position(read.positions.get(r.leg))
        })
        .filter(|r| {
            if !r.venue_order_ids.is_empty() {
                !live.iter().any(|order| is_order_of(r, ids_of_read(order)))
            } else {
                !live.iter().any(|order| {
                    order.side == r.side
                        && (order.reduce_only == Some(true) || order.close == Some(true))
                            == r.close_only
                })
            }
        })
        .map(|r| r.send_id.clone())
        .collect();
    let mut credit: Vec<(String, f64)> = Vec::new();
    let mut resynced: Vec<ReservationLeg> = Vec::new();
    let mut journals: Vec<ReservationFillJournal> = Vec::with_capacity(state.journals.len());
    for journal in &state.journals {
        let at = read.positions.get(journal.leg);
        if !ours(journal) || !known_position(at) || read.issued_at < journal.baseline_at {
            journals.push(journal.clone());
            continue;
        }
        if !resynced.contains(&journal.leg) {
            resynced.push(journal.leg);
        }
        journals.push(resync_journal(
            &state.sends,
            journal,
            at,
            read.issued_at,
            &mut credit,
        ));
    }
    let mut credited = Reservations {
        journals: journals.clone(),
        sends: credit_sends(&state.sends, &credit),
    };
    // the leg starts over from this read, and so does a send with no fill heard after it
    for index in 0..credited.sends.len() {
        let r = &credited.sends[index];
        if ours(r) && resynced.contains(&r.leg) && own_fills(&credited, &r.send_id).is_empty() {
            credited.sends[index].first_fill_at = None;
        }
    }
    let answered =
        |r: &Reservation| ours(r) && read_from(r) && known_position(read.positions.get(r.leg));
    // confirmed only where the leg's next move is read from these positions: a resynced or absent journal
    let sends: Vec<Reservation> = credited
        .sends
        .iter()
        .map(|r| {
            let shows_without_stop = || {
                live.iter().any(|order| {
                    is_order_of(r, ids_of_read(order))
                        && order.stop_loss.is_some()
                        && !valid_price(order.stop_loss.flatten())
                })
            };
            let contradicted = ours(r)
                && r.confirmed_bracket
                    .as_ref()
                    .is_some_and(|confirmed| read.issued_at >= confirmed.read_after)
                && shows_without_stop();
            // any read showing the order with no stop outweighs a confirmation still to come
            let shows_no_stop = ours(r) && r.late_confirmable.is_some() && shows_without_stop();
            let read_bracket = if contradicted {
                Reservation {
                    bracket_stop: None,
                    confirmed_bracket: None,
                    late_confirmable: None,
                    bracket_unread: true,
                    ..r.clone()
                }
            } else if shows_no_stop {
                Reservation {
                    late_confirmable: None,
                    ..r.clone()
                }
            } else {
                r.clone()
            };
            let mut confirmed = if r.filled_unconfirmed
                && answered(r)
                && (resynced.contains(&r.leg) || !journals.iter().any(|journal| on_leg(r, journal)))
            {
                confirm_filled(&credited, &read_bracket)
            } else {
                read_bracket
            };
            // lots filled under terms its order held before an accepted amend are in these positions now
            if confirmed.prior_fill.is_some()
                && confirmed.pending_amends.is_none()
                && !confirmed.settled_unaccepted
                && answered(&confirmed)
            {
                confirmed.prior_fill = None;
            }
            confirmed
        })
        .collect();
    let mut result = Reservations {
        sends: sends.clone(),
        journals,
    };
    // with no journal on the leg the next one starts from the store, which holds this read's positions
    for r in &sends {
        if !gone.contains(&r.send_id)
            || resynced.contains(&r.leg)
            || !may_have_filled_unheard(&result, r)
        {
            continue;
        }
        if result.journals.iter().any(|journal| on_leg(r, journal)) {
            result = blind_leg(&result, r, read.issued_at);
        }
    }
    release_absorbed(drop_settled_journals(without_sends(&result, &gone, false)))
}

/// The position is proven to hold `held` of what a resting reservation's row showed filled.
pub(crate) fn confirm_landed(r: &mut Reservation, held: f64) {
    let shown = r.filled_before_reserved.unwrap_or(0.0);
    let left = math_max(0.0, shown - held);
    r.filled_before_reserved = Some(left);
    r.filled_unconfirmed = left > noise(shown);
}

/// TS: confirmFilled. The position holds what a resting reservation's row showed filled.
pub(crate) fn confirm_filled(state: &Reservations, r: &Reservation) -> Reservation {
    let rest = Reservation {
        filled_unconfirmed: false,
        ..r.clone()
    };
    let keep = math_min(
        r.filled_before_reserved.unwrap_or(0.0),
        r.absorbed_native + sum_abs(&own_fills(state, &r.send_id)),
    );
    let grow = |terms: &ReservationTerms| ReservationTerms {
        native_size: terms.native_size + keep,
        ..terms.clone()
    };
    let Some(pending) = &r.pending_amends else {
        return Reservation {
            terms: ReservationTerms {
                native_size: r.terms.native_size + keep,
                ..rest.terms.clone()
            },
            ..rest
        };
    };
    let grown: Vec<ReservationPendingAmend> = pending
        .iter()
        .map(|a| ReservationPendingAmend {
            terms: grow(&a.terms),
            ..a.clone()
        })
        .collect();
    with_terms(&rest, &grow(&settled_terms(r)), &grown)
}

/// TS: showsTerms. A row shows amended terms once it carries their price (and trigger).
pub(crate) fn shows_terms(terms: &ReservationTerms, order: &Order) -> bool {
    let same = |a: Option<f64>, b: f64| a.is_some_and(|a| near(a, b, b.abs()));
    match terms.trigger {
        None => same(Some(order.price), terms.price),
        Some(trigger) => {
            same(Some(order.price), trigger)
                && (terms.market_filled
                    || same(
                        order
                            .extra
                            .as_ref()
                            .and_then(|extra| extra.conditional_order_price),
                        terms.price,
                    ))
        }
    }
}

/// TS: covers.
pub(crate) fn covers(terms: &ReservationTerms, order: &Order, amending: bool) -> bool {
    (!terms.amended && !amending) || shows_terms(terms, order)
}

/// TS: rowFillOf. Where a row's own terms fill.
pub(crate) fn row_fill_of(order: &Order) -> ReservationPriorFill {
    if order.order_type == OrderType::Limit {
        return ReservationPriorFill {
            price: order.price,
            market_filled: false,
        };
    }
    let limit = if order.order_type == OrderType::Market {
        None
    } else {
        order
            .extra
            .as_ref()
            .and_then(|extra| extra.conditional_order_price)
    };
    match limit {
        Some(limit) if valid_price(Some(limit)) => ReservationPriorFill {
            price: limit,
            market_filled: false,
        },
        _ => ReservationPriorFill {
            price: order.price,
            market_filled: true,
        },
    }
}

/// A working entry with only its leg terms and side set.
fn working_entry(
    side: OrderSide,
    price: f64,
    native_size: f64,
    market_filled: bool,
) -> WorkingEntry {
    WorkingEntry {
        price,
        native_size,
        market_filled,
        trigger: None,
        side,
        id: None,
        stop: None,
        known_stops: None,
        bracket_unread: false,
        close_only: false,
        filled: false,
        worst_fill: None,
        latest_rest: None,
        alternate_terms: false,
    }
}

fn fill_out(fill: ReservationPriorFill) -> Fill {
    Fill {
        price: fill.price,
        market_filled: fill.market_filled,
    }
}

/// The bracket a held send's entries carry (`withReservations`' `bracket`).
#[derive(Clone)]
struct Bracket {
    stop: Option<Option<f64>>,
    known_stops: Vec<f64>,
    bracket_unread: bool,
    close_only: bool,
}

impl Bracket {
    fn on(&self, entry: WorkingEntry) -> WorkingEntry {
        WorkingEntry {
            stop: self.stop,
            known_stops: (!self.known_stops.is_empty()).then(|| self.known_stops.clone()),
            bracket_unread: self.bracket_unread,
            close_only: self.close_only,
            ..entry
        }
    }
}

fn find_by<K, V: Clone>(table: &[(Rc<K>, V)], key: &Rc<K>) -> Option<V> {
    table
        .iter()
        .find(|(k, _)| Rc::ptr_eq(k, key))
        .map(|(_, value)| value.clone())
}

/// TS: withReservations. The book the gate reads, each held send counted once beside its own row.
/// New extra entries are fresh `Rc`s; the hooks it installs find rows and entries by `Rc::ptr_eq`.
pub fn with_reservations(book: &Book, state: &Reservations, account: &str, symbol: &str) -> Book {
    let held: Vec<&Reservation> = state
        .sends
        .iter()
        .filter(|r| on_trade(account, symbol, *r))
        .collect();
    let mut unowned: Vec<(OrderSide, &ReservationFill)> = Vec::new();
    for journal in state
        .journals
        .iter()
        .filter(|journal| on_trade(account, symbol, *journal))
    {
        for fill in &journal.fills {
            if fill.send_id.is_some() {
                continue;
            }
            if let Some(side) = fill.cleared_side {
                unowned.push((side, fill));
                continue;
            }
            // a hedge-mode fill that shrinks its leg opens nothing; one-way, either direction may open
            let side = side_of_move(journal.leg, fill.signed_native);
            if !closes_leg(side, journal.leg) {
                unowned.push((side, fill));
            }
        }
    }
    if held.is_empty() && unowned.is_empty() {
        return book.clone();
    }
    let mut brackets: Vec<(Rc<Order>, Option<f64>)> = Vec::new();
    let mut known: Vec<(Rc<Order>, Vec<f64>)> = Vec::new();
    let mut unread: Vec<Rc<Order>> = Vec::new();
    let mut worst_fills: Vec<(Rc<Order>, Fill)> = Vec::new();
    let mut used_rows: Vec<Rc<Order>> = Vec::new();
    let mut used_entries: Vec<Rc<WorkingEntry>> = Vec::new();
    let mut entries: Vec<Rc<WorkingEntry>> = Vec::new();
    let mut reservations: Vec<(Rc<WorkingEntry>, ReservationRef)> = Vec::new();
    let extra: &[Rc<WorkingEntry>] = book.extra_entries.as_deref().unwrap_or(&[]);
    for r in held {
        let row = book
            .orders
            .iter()
            .find(|o| {
                !used_rows.iter().any(|used| Rc::ptr_eq(used, o))
                    && is_working_opening_order(o, r.side, book.leg_of.as_ref())
                    && is_order_of(r, ids_of_order(o))
            })
            .cloned();
        if let Some(row) = &row {
            used_rows.push(row.clone());
        }
        let amends: &[ReservationPendingAmend] = r.pending_amends.as_deref().unwrap_or(&[]);
        // a pending amend may move or remove its stop: the farther of every bracket it may carry
        let stop = amends.iter().fold(r.bracket_stop, |wide, a| {
            wider_bracket(r.side, wide, a.bracket_stop)
        });
        // every known bracket it may carry, whichever of its amends the venue applied
        let mut stops: Vec<Option<Option<f64>>> = r
            .known_brackets
            .iter()
            .flatten()
            .map(|stop| Some(Some(*stop)))
            .collect();
        stops.push(r.bracket_stop);
        stops.extend(amends.iter().map(|a| a.bracket_stop));
        let known_stops = known_brackets_of(&stops);
        let bracket = Bracket {
            stop: if stop == Some(None) || valid_price(stop.flatten()) {
                stop
            } else {
                None
            },
            known_stops: known_stops.clone(),
            bracket_unread: bracket_unread_of(r, stop),
            close_only: r.close_only,
        };
        if let Some(row) = &row {
            if let Some(stop) = bracket.stop {
                brackets.push((row.clone(), stop));
            }
            if !known_stops.is_empty() {
                known.push((row.clone(), known_stops.clone()));
            }
            if bracket.bracket_unread {
                unread.push(row.clone());
            }
            // a stale row's remaining may hold lots filled unheard under worse terms: it pays that until a read
            if let Some(worst) = worst_fill_of(r)
                && !no_worse(r.side, &worst, &row_fill_of(row))
            {
                worst_fills.push((row.clone(), fill_out(worst)));
            }
        }
        let row_remaining = row.as_ref().map_or(0.0, |row| (book.native_remaining)(row));
        let entry = extra
            .iter()
            .find(|e| {
                !used_entries.iter().any(|used| Rc::ptr_eq(used, e))
                    && e.side == r.side
                    && e.id.as_ref().is_some_and(|id| r.client_ids.contains(id))
            })
            .cloned();
        if let Some(entry) = &entry {
            used_entries.push(entry.clone());
        }
        let entry_remaining = entry
            .as_ref()
            .filter(|entry| valid_size(entry.native_size))
            .map_or(0.0, |entry| entry.native_size);
        let fills = own_fills(state, &r.send_id);
        for fill in &fills {
            let price = if valid_price(Some(fill.price)) {
                fill.price
            } else {
                r.terms.price
            };
            let owned = Rc::new(bracket.on(WorkingEntry {
                filled: true,
                ..working_entry(r.side, price, fill.signed_native.abs(), true)
            }));
            entries.push(owned.clone());
            reservations.push((
                owned,
                ReservationRef {
                    send_id: r.send_id.clone(),
                    order_id: row.as_ref().map(|row| row.id.clone()),
                },
            ));
        }
        // an unsized close may take the whole position: it consumes every closing credit on its side
        if r.close_only && !(r.terms.native_size.is_finite() && r.terms.native_size > 0.0) {
            entries.push(Rc::new(WorkingEntry {
                close_only: true,
                ..working_entry(r.side, r.terms.price, f64::INFINITY, true)
            }));
            continue;
        }
        let filled = r.absorbed_native + sum_abs(&fills) - unconfirmed_filled(r);
        let mut prior = r.prior_fill.clone();
        let layers = layers_of(r);
        // with an amend unanswered the venue holds one layer's terms: the row's, or without a row the first (TEAL-504)
        let shown: Option<usize> = match (&row, &entry) {
            (Some(row), _) => layers.iter().position(|layer| covers(layer, row, true)),
            (None, Some(_)) => None,
            (None, None) => Some(0),
        };
        for (i, layer) in layers.iter().enumerate() {
            let row_covers = row
                .as_ref()
                .is_some_and(|row| covers(layer, row, r.pending_amends.is_some()))
                && valid_size(row_remaining);
            let covered = entry_remaining + if row_covers { row_remaining } else { 0.0 };
            let pending = layer.native_size - filled - covered;
            // a send of unknown size refuses what its row did, unless that row is back and does so itself
            let unknown = layer.native_size.is_nan() && row.is_none();
            if unknown || pending > noise(layer.native_size) {
                let priced = priced_at(r.side, layer, prior.as_ref());
                // the settled terms are the first layer: the order may still rest at older ones instead
                let latest_rest = if i == 0 { r.older_rest } else { None };
                let pending_layer = Rc::new(bracket.on(WorkingEntry {
                    trigger: priced.trigger,
                    worst_fill: priced.worst_fill.map(fill_out),
                    latest_rest,
                    alternate_terms: r.pending_amends.is_some() && shown != Some(i),
                    ..working_entry(r.side, priced.price, pending, priced.market_filled)
                }));
                entries.push(pending_layer.clone());
                let order_id = row
                    .as_ref()
                    .map(|row| row.id.clone())
                    .or_else(|| entry.as_ref().and_then(|entry| entry.id.clone()));
                reservations.push((
                    pending_layer,
                    ReservationRef {
                        send_id: r.send_id.clone(),
                        order_id,
                    },
                ));
            }
            prior = Some(worse_fill(r.side, prior.as_ref(), &fill_of(r.side, layer)));
        }
    }
    for (side, fill) in unowned {
        entries.push(Rc::new(WorkingEntry {
            filled: true,
            ..working_entry(side, fill.price, fill.signed_native.abs(), true)
        }));
    }
    let mut out = book.clone();
    let mut extra_entries = book.extra_entries.clone().unwrap_or_default();
    extra_entries.extend(entries);
    out.extra_entries = Some(extra_entries);
    if !brackets.is_empty() {
        let host = book.bracket_stop_of.clone();
        out.bracket_stop_of = Some(Rc::new(move |order: &Rc<Order>| {
            match find_by(&brackets, order) {
                Some(stop) => Some(stop),
                None => host.as_ref().and_then(|host| host(order)),
            }
        }));
    }
    if !known.is_empty() {
        let host = book.known_stops_of.clone();
        out.known_stops_of = Some(Rc::new(move |order: &Rc<Order>| {
            find_by(&known, order).or_else(|| host.as_ref().and_then(|host| host(order)))
        }));
    }
    if !unread.is_empty() {
        let host = book.bracket_unread_of.clone();
        out.bracket_unread_of = Some(Rc::new(move |order: &Rc<Order>| {
            unread.iter().any(|row| Rc::ptr_eq(row, order))
                || host.as_ref().is_some_and(|host| host(order))
        }));
    }
    if !worst_fills.is_empty() {
        let host = book.worst_fill_of.clone();
        out.worst_fill_of = Some(Rc::new(move |order: &Rc<Order>| {
            find_by(&worst_fills, order).or_else(|| host.as_ref().and_then(|host| host(order)))
        }));
    }
    if !reservations.is_empty() {
        let host = book.reservation_of.clone();
        out.reservation_of = Some(Rc::new(move |entry: &Rc<WorkingEntry>| {
            find_by(&reservations, entry).or_else(|| host.as_ref().and_then(|host| host(entry)))
        }));
    }
    out
}
