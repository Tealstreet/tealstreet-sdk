//! TS: enforcedRisk.ts. The pure policy every host calls before an opening order or a stop edit
//! (TEAL-452). Hosts resolve the inputs and pass them in; nothing here reads a store.
//!
//! Identity: every value TS compares by reference is an `Rc` here and is compared with
//! `Rc::ptr_eq` or `PtrKey` (see `types`): book rows and extra entries ([`EntrySource`]), walk
//! items (`Rc<WalkItem>`), beyond causes (`Rc<BeyondCause>`) and their `named` entries. A TS
//! `Set` of such values is a `Vec` in insertion order with pointer-equality membership.
//!
//! Sorting: TS `Array.prototype.sort` is stable; use the stable `sort_by` with
//! [`js_comparator_order`]. Rust's sort may panic on a comparator that is not a total order,
//! where V8 silently produces some order: keep comparators consistent, as the TS ones are.

use std::cmp::Ordering;
use std::rc::Rc;

use crate::types::{BracketEntry, Fill, OwnsEntryBracket};
use crate::types::{
    Leg, Order, OrderType, PositionSide, Refusal, StopEditRefusal, StopSize, StopSlice, StopState,
    UnknownBracketEntry, WorkingEntry,
};

pub(crate) mod auto_stop;
pub(crate) mod budget;
pub(crate) mod decide;
pub(crate) mod entry_stop;
pub(crate) mod exact;
pub(crate) mod exposure;
pub(crate) mod walk_trade;

/// Taker rate when the venue publishes none: the highest default-tier taker among graded perp venues.
pub const ENFORCED_RISK_FALLBACK_TAKER_FEE: f64 = 0.0006;

pub(crate) const EPSILON: f64 = 1e-9;
/// Risk-currency helpers round to six decimals; this tolerance never applies to native quantities.
pub(crate) const LOSS_EPSILON: f64 = 5e-7;
/// Tied prices whose every order the walk prices; past it the trade reads unbounded (fail closed).
pub(crate) const MAX_TIE_PRICES: usize = 6;
/// Events at one tied price past which its orders are not even listed.
pub(crate) const MAX_TIE_GROUP: usize = 8;
/// `2 ** (MAX_TIE_GROUP - 1)`.
pub(crate) const MAX_TIE_ORDERS: usize = 1 << (MAX_TIE_GROUP - 1);
/// Tie orders times the orders walked, past which the ties are not priced either.
pub(crate) const MAX_TIE_WORK: usize = MAX_TIE_ORDERS * 32;
/// Worlds the count walks for entries with more than one place before it bounds them all (TEAL-504).
pub(crate) const MAX_TERM_WORLDS: usize = 48;
/// `2 ** -36`: the part of an entry's size within which two splits of it are one world.
pub(crate) const MASS_GRAIN: f64 = 1.0 / 68_719_476_736.0;
/// Choices of bracket the venue floor walks for entries that have carried more than one.
pub(crate) const MAX_FLOOR_BRACKETS: usize = 16;

/// How a TS comparator's number orders two items (`NaN` and `0` are equal).
pub(crate) fn js_comparator_order(result: f64) -> Ordering {
    if result < 0.0 {
        Ordering::Less
    } else if result > 0.0 {
        Ordering::Greater
    } else {
        Ordering::Equal
    }
}

/// TS: EntrySource (`Order | EnforcedRiskWorkingEntry`): a book row or an extra entry, compared by
/// identity (`'status' in source` is the `Order` arm).
#[derive(Clone, Debug)]
pub(crate) enum EntrySource {
    Order(Rc<Order>),
    Entry(Rc<WorkingEntry>),
}

impl EntrySource {
    pub(crate) fn row(&self) -> BracketEntry<'_> {
        match self {
            EntrySource::Order(order) => BracketEntry::Order(order),
            EntrySource::Entry(entry) => BracketEntry::Entry(entry),
        }
    }
}

impl PartialEq for EntrySource {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (EntrySource::Order(a), EntrySource::Order(b)) => Rc::ptr_eq(a, b),
            (EntrySource::Entry(a), EntrySource::Entry(b)) => Rc::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// `ReadonlySet<EntrySource>`: insertion order, membership by identity.
pub(crate) type EntrySet = Vec<EntrySource>;

/// TS: BeyondCause. Shared as `Rc<BeyondCause>`: TS compares causes and their `named` by identity.
#[derive(Clone, Debug)]
pub(crate) struct BeyondCause {
    /// `stop?: number | null`.
    pub(crate) stop: Option<Option<f64>>,
    pub(crate) filled: bool,
    pub(crate) bracket_unread: bool,
    pub(crate) source: EntrySource,
    pub(crate) named: Rc<UnknownBracketEntry>,
}

/// TS: Lot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Lot {
    pub(crate) size: f64,
    pub(crate) price: f64,
}

/// TS: SidePosition.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SidePosition {
    pub(crate) native_size: f64,
    pub(crate) lots: Vec<Lot>,
}

/// TS: WalkedLeg (`EnforcedRiskLeg & Pick<EnforcedRiskWorkingEntry, 'worstFill' | 'latestRest' |
/// 'filled' | 'alternateTerms' | 'knownStops'>`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WalkedLeg {
    pub(crate) price: f64,
    pub(crate) native_size: f64,
    pub(crate) market_filled: bool,
    pub(crate) trigger: Option<f64>,
    pub(crate) worst_fill: Option<Fill>,
    pub(crate) latest_rest: Option<f64>,
    pub(crate) filled: bool,
    pub(crate) alternate_terms: bool,
    pub(crate) known_stops: Option<Vec<f64>>,
}

/// TS: WalkItem (`WalkEntry | WalkStop`, each `LossWalkOrder &` its role's fields). Shared as
/// `Rc<WalkItem>`: TS keys maps and sets by walk item identity. A "WalkStop" parameter is an
/// `Rc<WalkItem>` whose role is [`WalkRole::Stop`].
#[derive(Clone, Debug)]
pub(crate) struct WalkItem {
    pub(crate) order_type: OrderType,
    pub(crate) price: f64,
    pub(crate) amount: f64,
    pub(crate) filled: f64,
    pub(crate) remaining: f64,
    pub(crate) reduce_only: bool,
    pub(crate) role: WalkRole,
}

#[derive(Clone, Debug)]
pub(crate) enum WalkRole {
    Entry(WalkEntry),
    Stop(WalkStop),
}

/// TS: WalkEntry's own fields. `price` places it on the walk; `fill_price` is what it pays.
#[derive(Clone, Debug)]
pub(crate) struct WalkEntry {
    pub(crate) candidate: bool,
    pub(crate) fill_price: f64,
    /// Its own known bracket, which closes what it opens once the trade has gone flat before it fills.
    pub(crate) bracket: Option<f64>,
    /// The working entry it walks (never the candidate's legs).
    pub(crate) resting: Option<Rc<BeyondCause>>,
}

/// TS: WalkStop's own fields.
#[derive(Clone, Debug)]
pub(crate) struct WalkStop {
    /// A venue-proven position stop is cancelled when the position goes flat.
    pub(crate) position: bool,
    pub(crate) order_id: Option<String>,
    pub(crate) exit_price: f64,
    pub(crate) market_exit: bool,
    /// An entry's own bracket at or through that entry's price: it exists only once the entry has filled.
    pub(crate) at_own_fill: bool,
}

impl crate::walk::LossWalkOrder for WalkItem {
    fn order_type(&self) -> OrderType {
        self.order_type
    }
    fn price(&self) -> f64 {
        self.price
    }
    fn amount(&self) -> f64 {
        self.amount
    }
    fn filled(&self) -> f64 {
        self.filled
    }
    fn remaining(&self) -> f64 {
        self.remaining
    }
    fn reduce_only(&self) -> bool {
        self.reduce_only
    }
}

/// TS: ModelUnknown. Every value is also a [`Refusal`] and a [`StopEditRefusal`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ModelUnknown {
    UnknownSize,
    NoPrice,
    UnknownBracket,
    /// A stop past the market fires at once beside a fill that may land before or after it (TEAL-495).
    PastMarket,
}

impl From<ModelUnknown> for Refusal {
    fn from(unknown: ModelUnknown) -> Self {
        match unknown {
            ModelUnknown::UnknownSize => Refusal::UnknownSize,
            ModelUnknown::NoPrice => Refusal::NoPrice,
            ModelUnknown::UnknownBracket => Refusal::UnknownBracket,
            ModelUnknown::PastMarket => Refusal::PastMarket,
        }
    }
}

impl From<ModelUnknown> for StopEditRefusal {
    fn from(unknown: ModelUnknown) -> Self {
        match unknown {
            ModelUnknown::UnknownSize => StopEditRefusal::UnknownSize,
            ModelUnknown::NoPrice => StopEditRefusal::NoPrice,
            ModelUnknown::UnknownBracket => StopEditRefusal::UnknownBracket,
            ModelUnknown::PastMarket => StopEditRefusal::PastMarket,
        }
    }
}

/// TS: TradeModel. `beyond_by_view` keeps TS's object key insertion order (spreads overwrite in
/// place), since `newlyBeyond` iterates it: a `Vec` of `(view, causes)`, one row per view.
#[derive(Clone, Debug)]
pub(crate) struct TradeModel {
    // `side`, `override_stop_protects_nothing` and `entry_fills` are read only by the stop-edit and
    // opening-amend decisions, ported in a later TEAL-657 row
    #[allow(dead_code)]
    pub(crate) side: PositionSide,
    pub(crate) stop_state: StopState,
    /// Infinity when the trade's loss is unbounded (no stop, or part of it unstopped).
    pub(crate) committed_loss: f64,
    pub(crate) max_loss: f64,
    pub(crate) slices: Vec<StopSlice>,
    pub(crate) entries_beyond_last_stop: usize,
    pub(crate) candidate_beyond_last_stop: bool,
    pub(crate) unknown: Option<ModelUnknown>,
    pub(crate) unknown_bracket_entries: Option<Vec<UnknownBracketEntry>>,
    pub(crate) beyond_unknown_entries: Option<Vec<UnknownBracketEntry>>,
    pub(crate) beyond_causes: Option<Vec<Rc<BeyondCause>>>,
    pub(crate) resting: Option<Vec<Rc<BeyondCause>>>,
    pub(crate) beyond_by_view: Option<Vec<(String, Vec<Rc<BeyondCause>>)>>,
    pub(crate) mixed_brackets: bool,
    pub(crate) override_stop_priced: bool,
    #[allow(dead_code)]
    pub(crate) override_stop_protects_nothing: bool,
    pub(crate) worlds_unpriced: bool,
    pub(crate) flat_dropped_stops: bool,
    pub(crate) riding_bracket: Option<f64>,
    pub(crate) venue_floor: f64,
    #[allow(dead_code)]
    pub(crate) entry_fills: Option<Vec<(f64, f64)>>,
}

/// `ModelOptions.stopOverride` (also `withStopAt`'s, `listedCommittedLoss`'s and
/// `exactVenueWorlds`'s `override`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StopOverride {
    pub(crate) order_id: String,
    pub(crate) price: f64,
    pub(crate) native_size: Option<StopSize>,
}

/// TS: ModelOptions. TS `x?: boolean` flags read only for truthiness are `bool` (false absent).
#[derive(Clone, Debug, Default)]
pub(crate) struct ModelOptions {
    pub(crate) candidate_legs: Option<Vec<Leg>>,
    pub(crate) attached_stop: Option<f64>,
    /// With no `attached_stop`, the candidate carries `ridingBracket` as its own bracket (a resting rider).
    pub(crate) carry_bracket: bool,
    pub(crate) without_working_entries: bool,
    /// Working entries walked as if cancelled (by their row or extra entry). An empty set is still `Some`.
    pub(crate) exclude_entries: Option<EntrySet>,
    /// Walk only the working entries with no known stop of their own.
    pub(crate) unbracketed_only: bool,
    pub(crate) stop_override: Option<StopOverride>,
    /// Every working entry on the side carries this as its own stop (TEAL-517).
    pub(crate) entry_brackets_at: Option<f64>,
    /// With `entry_brackets_at`, only these working entries carry it; the rest keep their own (TEAL-645).
    pub(crate) entry_brackets_for: Option<OwnsEntryBracket>,
    /// These unread-bracket entries carry it at the side's record (TEAL-494).
    pub(crate) unread_brackets_at: Option<EntrySet>,
}
