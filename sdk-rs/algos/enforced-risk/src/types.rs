//! The TS data shapes the enforced-risk policy reads and returns (`enforcedRisk.ts`'s exported
//! interfaces and the safe-cex types it reads), serialized exactly as the TS JSON.
//!
//! Identity rule: TS keys maps and sets by object identity (`Map<Order, …>`, `===`, `includes(obj)`),
//! so every value TS compares that way lives in an `Rc` and is compared with `Rc::ptr_eq` or
//! [`PtrKey`]. A modified copy (`{ ...x, field }`) is a fresh `Rc::new`, never a mutation in place.

use std::fmt;
use std::rc::Rc;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::currency::RiskCurrencyContext;
use crate::messages::MessageInfo;
use crate::settings::AccountPolicy;

/// A price, size or amount the policy can use: finite and above zero.
pub(crate) fn is_positive_finite(x: f64) -> bool {
    x.is_finite() && x > 0.0
}

/// Serde for a TS field typed `x?: T | null`: absent is `None`, `null` is `Some(None)`. Use with
/// `#[serde(default, with = "nullable", skip_serializing_if = "Option::is_none")]`.
pub mod nullable {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<T: Serialize, S: Serializer>(
        value: &Option<Option<T>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(Some(inner)) => inner.serialize(serializer),
            _ => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Option<T>>, D::Error> {
        Option::<T>::deserialize(deserializer).map(Some)
    }
}

/// A TS literal-boolean field (`send: true`, `exempt: true`): (de)serializes only as `B`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Literal<const B: bool>;

impl<const B: bool> Serialize for Literal<B> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(B)
    }
}

impl<'de, const B: bool> Deserialize<'de> for Literal<B> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if bool::deserialize(deserializer)? == B {
            Ok(Literal)
        } else {
            Err(D::Error::custom(format!("expected {B}")))
        }
    }
}

/// Pointer identity of an `Rc`, usable as a map key. The key holds the `Rc`, so its address can
/// never be freed and reused while a map still names it. Never iterate a `BTreeMap<PtrKey, _>`
/// where order reaches output: addresses order arbitrarily.
#[derive(Clone)]
pub struct PtrKey {
    address: usize,
    _held: Rc<dyn std::any::Any>,
}

impl PtrKey {
    pub fn of<T: 'static>(value: &Rc<T>) -> Self {
        PtrKey {
            address: Rc::as_ptr(value).cast::<()>() as usize,
            _held: value.clone(),
        }
    }
}

impl fmt::Debug for PtrKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PtrKey({:#x})", self.address)
    }
}

impl PartialEq for PtrKey {
    fn eq(&self, other: &Self) -> bool {
        self.address == other.address
    }
}

impl Eq for PtrKey {}

impl PartialOrd for PtrKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for PtrKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.address.cmp(&other.address)
    }
}

impl std::hash::Hash for PtrKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.address.hash(state);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OrderSide {
    Buy,
    Sell,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OrderType {
    #[serde(rename = "market")]
    Market,
    #[serde(rename = "limit")]
    Limit,
    #[serde(rename = "conditional")]
    Conditional,
    #[serde(rename = "stop_market")]
    StopLoss,
    #[serde(rename = "take_profit_market")]
    TakeProfit,
    #[serde(rename = "trailing_stop_market")]
    TrailingStopLoss,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OrderStatus {
    Open,
    Closed,
    Canceled,
    Creating,
    Updating,
    Canceling,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PositionSide {
    Long,
    Short,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PositionMode {
    #[serde(rename = "hedged")]
    Hedged,
    #[serde(rename = "oneway")]
    OneWay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OrderStopScope {
    Position,
    Standalone,
}

/// safe-cex `Order`: only the fields the policy reads.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Order {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub status: OrderStatus,
    pub symbol: String,
    #[serde(rename = "type")]
    pub order_type: OrderType,
    pub side: OrderSide,
    pub price: f64,
    pub amount: f64,
    pub filled: f64,
    pub remaining: f64,
    pub reduce_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_order_id: Option<String>,
    pub last_update: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub take_profit: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_loss: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<OrderExtra>,
}

impl Order {
    /// Attached to another order, so not the position's own stop. A venue can name a group as the parent of a
    /// stop that stands alone, and marks that stop (Orderly, TEAL-936).
    pub fn is_attached(&self) -> bool {
        self.parent_id.is_some()
            && self.extra.as_ref().and_then(|extra| extra.stop_scope)
                != Some(OrderStopScope::Standalone)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderExtra {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_scope: Option<OrderStopScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditional_order_price: Option<f64>,
    /// Fills in the unit an amend's amount is in; `Order::filled` may be base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filled_in_placement_units: Option<f64>,
}

/// safe-cex `Position`: only the fields the policy reads. `notional` is required and nullable.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Position {
    pub symbol: String,
    pub side: PositionSide,
    pub entry_price: f64,
    #[serde(default)]
    pub notional: Option<f64>,
    pub contracts: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position_mode: Option<PositionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<PositionExtra>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PositionExtra {
    /// `number | null`; both mean "no native evidence" to `nativePositionSize`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contracts_native: Option<f64>,
}

/// safe-cex `Market`: only the fields the policy reads.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Market {
    pub symbol: String,
    pub base: String,
    pub quote: String,
    pub precision: Precision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract_size: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_inverse: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_spot: Option<bool>,
    /// `OptionTerms`; only its presence (truthiness) is read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub info: Option<MarketInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taker_fee: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Precision {
    pub amount: f64,
    pub price: f64,
}

/// `Market.info` (`any`): only `isQuanto` is read, for truthiness.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarketInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_quanto: Option<bool>,
}

/// `{ readonly long?: number; readonly short?: number }`, per position side.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerSide {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short: Option<f64>,
}

/// TS: EnforcedRiskLeg.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Leg {
    pub price: f64,
    pub native_size: f64,
    pub market_filled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<f64>,
}

/// TS: EnforcedRiskFill.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Fill {
    pub price: f64,
    pub market_filled: bool,
}

/// TS: EnforcedRiskWorkingEntry (extends EnforcedRiskLeg). Held as `Rc` in `Book::extra_entries`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkingEntry {
    pub price: f64,
    pub native_size: f64,
    pub market_filled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<f64>,
    pub side: OrderSide,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, with = "nullable", skip_serializing_if = "Option::is_none")]
    pub stop: Option<Option<f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_stops: Option<Vec<f64>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bracket_unread: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub close_only: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub filled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worst_fill: Option<Fill>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_rest: Option<f64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub alternate_terms: bool,
}

/// TS: EnforcedRiskUnknownBracketEntry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnknownBracketEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    pub side: OrderSide,
    pub price: f64,
    pub native_size: f64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub filled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub add_stop_at: Option<f64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancelling: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EntryStopReplacementScope {
    Order,
    Position,
    Unknown,
}

/// TS: EnforcedRiskEntryStopReplacement.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryStopReplacement {
    pub scope: EntryStopReplacementScope,
    pub replaces_previous: bool,
}

/// TS: EnforcedRiskCandidate.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Candidate {
    pub side: OrderSide,
    pub legs: Vec<Leg>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reduce_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closes_position: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position_side: Option<PositionSide>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attached_stop: Option<f64>,
    /// `ownStop?: true`. `attached_stop` is the trader's own, on a side Auto SL does not manage.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own_stop: bool,
}

/// `Omit<EnforcedRiskCandidate, 'legs' | 'attachedStop'>` (`EnforcedRiskAutoStopOptions.candidate`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateHead {
    pub side: OrderSide,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reduce_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closes_position: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position_side: Option<PositionSide>,
}

/// `EnforcedRiskBook.reservationOf`'s answer: the send and the row it matched.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReservationRef {
    pub send_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
}

pub type OrderHook<T> = Rc<dyn Fn(&Rc<Order>) -> T>;
pub type EntryHook<T> = Rc<dyn Fn(&Rc<WorkingEntry>) -> T>;

/// TS: `EnforcedRiskBook.entryStopRefused`: the entries the venue's engine refuses, before sending, when they carry a
/// stop loss (TEAL-1038).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryStopRefused {
    pub resting: bool,
    pub market: bool,
}

/// TS: EnforcedRiskBook. Not serde: the parity layer builds books itself. Hooks receive the very
/// `Rc` stored in `orders` / `extra_entries`, so identity-keyed hooks (`withReservations`) resolve.
#[derive(Clone)]
pub struct Book {
    pub ctx: RiskCurrencyContext,
    pub policy: AccountPolicy,
    pub adjusted_balance: f64,
    pub positions: Vec<Position>,
    pub positions_loaded: bool,
    pub orders: Vec<Rc<Order>>,
    pub native_remaining: OrderHook<f64>,
    pub reference_price: Option<f64>,
    pub lot_step: Option<f64>,
    pub planned_stops: Option<PerSide>,
    pub farthest_brackets: PerSide,
    pub reduce_only_market: bool,
    pub attached_stop_on_resting: bool,
    pub entry_stop_refused: Option<EntryStopRefused>,
    /// `partialStopMinimum`: per position side, what a stop loss closing only part of the position must be worth at its
    /// trigger price (`partial_stop_minimum`).
    pub partial_stop_minimum: Option<PerSide>,
    pub entry_stop_replacement_of: Option<OrderHook<Option<EntryStopReplacement>>>,
    /// `number | null | undefined`: `None` undefined, `Some(None)` null.
    pub bracket_stop_of: Option<OrderHook<Option<Option<f64>>>>,
    pub known_stops_of: Option<OrderHook<Option<Vec<f64>>>>,
    pub bracket_unread_of: Option<OrderHook<bool>>,
    pub leg_of: Option<OrderHook<Option<PositionSide>>>,
    pub worst_fill_of: Option<OrderHook<Option<Fill>>>,
    pub extra_entries: Option<Vec<Rc<WorkingEntry>>>,
    pub reservation_of: Option<EntryHook<Option<ReservationRef>>>,
    pub frozen_max_loss: Option<PerSide>,
    pub auto_stop_max_adverse_move_bps: Option<PerSide>,
    /// `autoStopLoss?: true`. Only words messages (TEAL-615): no decision, size or price reads it.
    pub auto_stop_loss: bool,
}

impl fmt::Debug for Book {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hook = |present: bool| if present { "Some(<fn>)" } else { "None" };
        f.debug_struct("Book")
            .field("ctx", &self.ctx)
            .field("policy", &self.policy)
            .field("adjusted_balance", &self.adjusted_balance)
            .field("positions", &self.positions)
            .field("positions_loaded", &self.positions_loaded)
            .field("orders", &self.orders)
            .field("native_remaining", &"<fn>")
            .field("reference_price", &self.reference_price)
            .field("lot_step", &self.lot_step)
            .field("planned_stops", &self.planned_stops)
            .field("farthest_brackets", &self.farthest_brackets)
            .field("reduce_only_market", &self.reduce_only_market)
            .field("attached_stop_on_resting", &self.attached_stop_on_resting)
            .field("entry_stop_refused", &self.entry_stop_refused)
            .field("partial_stop_minimum", &self.partial_stop_minimum)
            .field(
                "entry_stop_replacement_of",
                &hook(self.entry_stop_replacement_of.is_some()),
            )
            .field("bracket_stop_of", &hook(self.bracket_stop_of.is_some()))
            .field("known_stops_of", &hook(self.known_stops_of.is_some()))
            .field("bracket_unread_of", &hook(self.bracket_unread_of.is_some()))
            .field("leg_of", &hook(self.leg_of.is_some()))
            .field("worst_fill_of", &hook(self.worst_fill_of.is_some()))
            .field("extra_entries", &self.extra_entries)
            .field("reservation_of", &hook(self.reservation_of.is_some()))
            .field("frozen_max_loss", &self.frozen_max_loss)
            .field(
                "auto_stop_max_adverse_move_bps",
                &self.auto_stop_max_adverse_move_bps,
            )
            .field("auto_stop_loss", &self.auto_stop_loss)
            .finish()
    }
}

/// TS: EnforcedRiskRefusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Refusal {
    NoStop,
    NotFullyStopped,
    NeedsAttachedStop,
    OverRisked,
    ExceedsMaxLoss,
    BeyondLastStop,
    UnknownSize,
    PositionsNotLoaded,
    NoPrice,
    InvalidFeeOrBuffer,
    UnknownBracket,
    PastMarket,
    RestingNeedsStop,
    /// The order's own stop is at or past the price it fills at, so it closes nothing (TEAL-1281).
    OwnStopWrongSide,
}

/// TS: EnforcedRiskWarning.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Warning {
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_info: Option<MessageInfo>,
    pub entries: Vec<UnknownBracketEntry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AllowWhy {
    Reducing,
    ModeOff,
    Exempt,
    NotEnforcedMarket,
}

/// TS: EnforcedRiskDecision. `Extract<…, { kind: 'refuse' }>` is [`RefuseDecision`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Decision {
    Allow { why: AllowWhy },
    Fits(FitsDecision),
    Cap(CapDecision),
    Refuse(RefuseDecision),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FitsDecision {
    pub reducing_size: f64,
    pub opening_size: f64,
    pub committed_loss: f64,
    pub max_loss: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapDecision {
    pub reducing_size: f64,
    pub opening_size: f64,
    pub available_size: f64,
    pub committed_loss: f64,
    pub max_loss: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefuseDecision {
    pub reason: Refusal,
    pub reducing_size: f64,
    pub opening_size: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committed_loss: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_loss: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<Warning>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown_bracket_entries: Option<Vec<UnknownBracketEntry>>,
}

/// TS: EnforcedRiskStopState.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StopState {
    None,
    Planned,
    Fully,
    SizedLadder,
    Partially,
}

/// TS: EnforcedRiskStopSlice.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StopSlice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    pub price: f64,
    pub closed_size: f64,
    pub loss: f64,
}

/// TS: EnforcedRiskExposure.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Exposure {
    pub reducing_size: f64,
    pub opening_size: f64,
    pub opening_side: PositionSide,
    pub unknown: bool,
}

/// TS: EnforcedRiskClassifyOptions (defaults: `pendingCloses` 0, `reduceOnlyMarket` false).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifyOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_closes: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reduce_only_market: Option<bool>,
}

/// TS: EnforcedRiskGateMode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GateMode {
    Cap,
    Refuse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SendReserve {
    Send,
    Close,
}

/// TS: EnforcedRiskSend.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Send {
    pub native_size: f64,
    pub reduce_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserve: Option<SendReserve>,
    #[serde(default, with = "nullable", skip_serializing_if = "Option::is_none")]
    pub bracket_stop: Option<Option<f64>>,
}

/// TS: EnforcedRiskOutcome, discriminated by the literal `send`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Outcome {
    Sent(SentOutcome),
    NotSent(NotSentOutcome),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SentOutcome {
    pub send: Literal<true>,
    pub native_size: f64,
    pub capped: bool,
    pub decision: Decision,
    pub sends: Vec<Send>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotSentOutcome {
    pub send: Literal<false>,
    /// Always `Cap` or `Refuse`.
    pub decision: Decision,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_info: Option<MessageInfo>,
}

/// TS: EnforcedRiskBudget.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Budget {
    pub side: PositionSide,
    pub stop_state: StopState,
    pub committed_loss: f64,
    pub max_loss: f64,
    pub remaining: f64,
    pub over_by: f64,
    pub resting_entries_risk: f64,
    pub entries_beyond_last_stop: usize,
    pub slices: Vec<StopSlice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<Warning>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_size: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_size_is_lower_bound: Option<bool>,
}

/// `Omit<EnforcedRiskLeg, 'nativeSize'>` (`readEnforcedRiskBudget`'s `assumedFill`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssumedFill {
    pub price: f64,
    pub market_filled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<f64>,
}

/// A working entry as a host predicate sees it: a book row or an extra entry (TS
/// `Order | EnforcedRiskWorkingEntry`). Compare by address to know which one it is.
#[derive(Clone, Copy, Debug)]
pub enum BracketEntry<'a> {
    Order(&'a Order),
    Entry(&'a WorkingEntry),
}

/// A host callback option, compared by identity. Not serde: a host builds it.
pub struct HostFn<F: ?Sized>(pub Rc<F>);

impl<F: ?Sized> Clone for HostFn<F> {
    fn clone(&self) -> Self {
        HostFn(self.0.clone())
    }
}

impl<F: ?Sized> fmt::Debug for HostFn<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HostFn(<fn>)")
    }
}

impl<F: ?Sized> PartialEq for HostFn<F> {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

/// `ownsStop`: which loss-side stops auto stop loss owns besides `stopOrderId` (TEAL-645).
pub type OwnsStop = HostFn<dyn Fn(&Order) -> bool>;
/// `ownsEntryBracket`: which working entries carry the auto stop as their own stop.
pub type OwnsEntryBracket = HostFn<dyn Fn(BracketEntry<'_>) -> bool>;

/// TS: EnforcedRiskAutoStopOptions.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoStopOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_order_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_legs: Option<Vec<Leg>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<CandidateHead>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liquidation_price: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liquidation_buffer_bps: Option<f64>,
    /// Omitted, every loss-side stop is owned; every other stop is the trader's, never moved.
    #[serde(skip)]
    pub owns_stop: Option<OwnsStop>,
    /// Omitted, every working entry carries the price as its own stop.
    #[serde(skip)]
    pub owns_entry_bracket: Option<OwnsEntryBracket>,
}

/// `Omit<EnforcedRiskAutoStopOptions, 'candidateLegs'>` (`autoStopOpening`, `readEnforcedRiskBudget`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoStopOpeningOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_order_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<CandidateHead>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liquidation_price: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liquidation_buffer_bps: Option<f64>,
    #[serde(skip)]
    pub owns_stop: Option<OwnsStop>,
    #[serde(skip)]
    pub owns_entry_bracket: Option<OwnsEntryBracket>,
}

/// `Extract<EnforcedRiskAutoStop, { kind: 'price' }>` without the tag.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoStopAt {
    pub price: f64,
    pub clamped_by_liquidation: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clamped_by_venue_band: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutoStopNoneReason {
    NotEnforced,
    Flat,
    Unknown,
    PastMaxLoss,
    NoFit,
    Liquidation,
    /// An owned stop-limit rests where a market stop would fit: cancelling it is the action (TEAL-614).
    StopLimit,
}

/// `Extract<EnforcedRiskAutoStop, { kind: 'none' }>` without the tag.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoStopNone {
    pub reason: AutoStopNoneReason,
    /// TS: blockedBy. Why no stop fits, on `noFit` and `pastMaxLoss` (TEAL-736); `None` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_by: Option<AutoStopBlock>,
    /// TS `minStopDistancePct`, from `autoStopOpening` on `noFit` only: the add floor alone kept
    /// every whole lot out, as more fit without it (TEAL-844).
    #[serde(
        default,
        rename = "minStopDistancePct",
        skip_serializing_if = "Option::is_none"
    )]
    pub min_stop_distance_percent: Option<f64>,
}

/// TS: EnforcedRiskAutoStopBlock. What keeps the stop from sitting nearer: one tick past the
/// market, or past the deepest entry on the side (a resting one or the order's own leg).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoStopBlock {
    pub kind: AutoStopBlockKind,
    pub price: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutoStopBlockKind {
    Market,
    Entry,
}

/// TS: EnforcedRiskAutoStopRefused, without the tag.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoStopRefused {
    pub price: f64,
    pub reason: Refusal,
    /// TS `minStopDistancePct`, from `autoStopOpening` only: the trade is over its max loss at the
    /// add floor's own price, and the smallest size fits without the floor (TEAL-844). The host
    /// still decides the order at `price` on the real book; only a refusal there is the floor's.
    #[serde(
        default,
        rename = "minStopDistancePct",
        skip_serializing_if = "Option::is_none"
    )]
    pub min_stop_distance_percent: Option<f64>,
}

/// TS: EnforcedRiskAutoStop.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum AutoStop {
    Price(AutoStopAt),
    None(AutoStopNone),
}

/// `EnforcedRiskAutoStop | EnforcedRiskAutoStopRefused` (`autoStopPrice`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum AutoStopOrRefused {
    Price(AutoStopAt),
    None(AutoStopNone),
    Refused(AutoStopRefused),
}

/// The `price` arm of EnforcedRiskAutoStopOpening, without the tag.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoStopOpeningAt {
    pub price: f64,
    pub clamped_by_liquidation: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clamped_by_venue_band: bool,
    pub legs: Vec<Leg>,
    pub requested_size: f64,
    pub sent_size: f64,
    /// TS `minStopDistancePct`: present only when the floor lowered the admitted whole lots.
    #[serde(
        default,
        rename = "minStopDistancePct",
        skip_serializing_if = "Option::is_none"
    )]
    pub min_stop_distance_percent: Option<f64>,
}

/// TS: EnforcedRiskAutoStopOpening.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum AutoStopOpening {
    Price(AutoStopOpeningAt),
    None(AutoStopNone),
    Refused(AutoStopRefused),
}

/// TS: EnforcedRiskStopEditRefusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StopEditRefusal {
    OverRisked,
    ExceedsMaxLoss,
    NoPrice,
    UnknownSize,
    InvalidFeeOrBuffer,
    StopNotFound,
    NotReduceOnly,
    StopCoversLess,
    PastMarket,
    UnknownBracket,
    RemovesEntryStop,
    BeyondLastStop,
}

/// TS: EnforcedRiskStopSize, `number | 'whole'`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StopSize {
    Native(f64),
    Whole,
}

impl Serialize for StopSize {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            StopSize::Native(size) => serializer.serialize_f64(*size),
            StopSize::Whole => serializer.serialize_str("whole"),
        }
    }
}

impl<'de> Deserialize<'de> for StopSize {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match serde_json::Value::deserialize(deserializer)? {
            serde_json::Value::String(text) if text == "whole" => Ok(StopSize::Whole),
            serde_json::Value::Number(number) => number
                .as_f64()
                .map(StopSize::Native)
                .ok_or_else(|| D::Error::custom("unreadable stop size")),
            _ => Err(D::Error::custom("expected a number or \"whole\"")),
        }
    }
}

/// TS: EnforcedRiskStopEditDecision.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum StopEditDecision {
    Allow(StopEditAllow),
    Snap(StopEditSnap),
    Refuse(StopEditRefuse),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StopEditAllow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<Warning>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StopEditSnap {
    pub price: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_size: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<Warning>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StopEditRefuse {
    pub reason: StopEditRefusal,
    /// `number | null`, always present.
    #[serde(default)]
    pub max_loss_price: Option<f64>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<Warning>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_info: Option<MessageInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown_bracket_entries: Option<Vec<UnknownBracketEntry>>,
}

/// TS: EnforcedRiskEntryStopAmend.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryStopAmend {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_stop: Option<f64>,
    /// `number | null`, always present.
    #[serde(default)]
    pub to_stop: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
}

/// TS: EnforcedRiskStopEdit, using the host's captured old terms.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StopEdit {
    pub order_id: String,
    pub from_price: f64,
    pub to_price: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_native_size: Option<StopSize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_native_size: Option<StopSize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reduce_only: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AmendMode {
    Snap,
    Refuse,
}

/// TS: EnforcedRiskOpeningAmend. Quantities are remaining native sizes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpeningAmend {
    pub order_id: String,
    pub to_price: f64,
    pub to_native_size: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_limit_price: Option<f64>,
    /// The host knows that here a stop that is part of the order, or that is listed at size 0, covers a new size after a
    /// part fill too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stop_follows_part_fill: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OpeningAmendRefusal {
    Risk(Refusal),
    Amend(OpeningAmendOrderRefusal),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OpeningAmendOrderRefusal {
    OrderNotFound,
    StopCoversLess,
    NotOpeningOrder,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum OpeningAmendDecision {
    Allow,
    Cap(OpeningAmendCap),
    Refuse(OpeningAmendRefuse),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpeningAmendCap {
    pub adjusted: crate::messages::AmendAdjusted,
    pub price: f64,
    pub native_size: f64,
    pub committed_loss: f64,
    pub max_loss: f64,
    pub message: String,
    pub message_info: MessageInfo,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpeningAmendRefuse {
    pub reason: OpeningAmendRefusal,
    pub fitting_price: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown_bracket_entries: Option<Vec<UnknownBracketEntry>>,
    pub message: String,
    pub message_info: MessageInfo,
}

#[cfg(test)]
mod tests {
    use super::*;

    // a key to a freed row once matched whatever reused its address, which made cached walks
    // answer for the wrong orders depending on what earlier books had allocated
    #[test]
    fn a_ptr_key_keeps_its_value_alive() {
        let row = Rc::new(1.0_f64);
        let key = PtrKey::of(&row);
        drop(row);
        let other = Rc::new(2.0_f64);
        assert_ne!(key, PtrKey::of(&other));
    }
}
