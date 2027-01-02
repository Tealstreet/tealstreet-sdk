//! TS: enforcedRiskAutoStopState.ts. The leaf state the opening decision and the maintainer share: the
//! setting, the frozen max loss, the exclusions and which stops are auto stop loss's (TEAL-645). The
//! jotai store becomes [`AutoStopState`]; its writer and reader become outboxes the host drains.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use safe_cex_num::{js_number_string, math_max, math_min, number_from_string};
use serde_json::{Map, Value};

use super::client_order_id::{AUTO_STOP_CLOID_PREFIX, is_auto_stop_client_order_id};
use super::closed_trade::{Watch, WatchKey};
use super::owned_record::{
    AutoStopOwned, MAX_RECORDED_PER_ACCOUNT, OwnedMap, OwnedTimes, merge_auto_stop_owned,
    read_auto_stop_owned, read_auto_stop_owned_for, recorded_at,
};
use crate::attached_legs::is_working_opening_row;
use crate::settings::{
    AccountPolicy, MaxLoss, ModeSettings, frozen_max_loss_for, resolve_enforced_risk_account,
};
use crate::types::{
    AutoStopOptions, Book, BracketEntry, HostFn, Market, Order, OrderSide, OrderStatus,
    OrderStopScope, OrderType, PerSide, Position, PositionSide, is_positive_finite,
};
use crate::venues::{
    AutoStopKind, AutoStopVenueSupport, auto_stop_unavailable_message, auto_stop_venue_support,
};

/// A position row as the host reads it. The crate's `Position` carries no `liquidationPrice`.
#[derive(Clone, Debug, PartialEq)]
pub struct HostPosition {
    pub position: Position,
    pub liquidation_price: Option<f64>,
}

/// TS: OWNERSHIP_SETTLE_MS.
pub const OWNERSHIP_SETTLE_MS: f64 = 12_000.0;
/// TS: OWNERSHIP_GIVE_UP_MS.
pub const OWNERSHIP_GIVE_UP_MS: f64 = 30_000.0;
const READ_INTERVAL_MS: f64 = 10_000.0;
const LATE_READ_INTERVAL_MS: f64 = 30_000.0;
const LATE_READ_FOR_MS: f64 = 10.0 * 60_000.0;
const RECHECK_SETTLE_MS: f64 = 2_000.0;
const RECHECK_READ_INTERVAL_MS: f64 = 2_000.0;
/// TS: OWN_LEG_MEMORY_MS.
pub const OWN_LEG_MEMORY_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;
/// TS: LEGACY_ADOPTION_WINDOW_MS.
pub const LEGACY_ADOPTION_WINDOW_MS: f64 = 10.0 * 60_000.0;
/// TS: LEGS_FLAT.
const LEGS_FLAT: &str = "flat";
/// TS: LEGS_PARTIAL. The `legs` key prefix of a Bybit market entry's Partial (TEAL-692).
const LEGS_PARTIAL: &str = "partial";
/// TS: LEGS_SENT and LEGS_SHOWN. Markers beside a sent Orderly or WOO entry's price (TEAL-940).
const LEGS_SENT: &str = "sent";
const LEGS_SHOWN: &str = "shown";
/// TS: LEGS_REPLACED. The `legs` key prefix on WOO, where a trader's whole stop may rest beside
/// ours at the same price: read only by `adopt_own_legs_after_fill` (TEAL-939).
const LEGS_REPLACED: &str = "replaced|";
/// TS: REPLACEMENT_OVERLAP_MS.
const REPLACEMENT_OVERLAP_MS: f64 = 5_000.0;
const SEEN_MAP_CAP: usize = 512;
/// TS: CORE_CREDITS_TRADER_STOPS. The pinned core cannot tell the trader's stops apart (SDK #4329).
pub const CORE_CREDITS_TRADER_STOPS: bool = false;

/// TS: FULL_STOP_VENUES. One Full stop per side, moved on an add (TEAL-644/645, TEAL-936, TEAL-939).
const FULL_STOP_VENUES: [&str; 11] = [
    "bybit",
    "bybitinverse",
    "bybitdemo",
    "hyrotrader",
    "woofi",
    "kodiakfi",
    "mode",
    "what",
    "bitunix",
    "paper",
    "woo",
];
/// TS: ORDERLY_VENUES. One stop and take profit pair per position, replaced whole by any new stop,
/// whoever set it (TEAL-936).
const ORDERLY_VENUES: [&str; 4] = ["woofi", "kodiakfi", "mode", "what"];
/// TS: SLOT_VENUES. Bybit's API, the demo account's included: Full slot rows carry
/// `stopScope: position`.
const SLOT_VENUES: [&str; 4] = ["bybit", "bybitinverse", "bybitdemo", "paper"];
/// TS: TRADER_WHOLE_STOP_VENUES. Auto stop loss keeps its own stops there as before, but never
/// sends a whole one beside the trader's: both venues refuse a second (TEAL-939).
const TRADER_WHOLE_STOP_VENUES: [&str; 5] = ["okx", "okxdemo", "okxeu", "okxeudemo", "blofin"];
/// TS: PAIRED_BY_REPLACEMENT_VENUES. The engine cancels a whole stop or take profit to send it
/// again as a pair with the other one just placed.
const PAIRED_BY_REPLACEMENT_VENUES: [&str; 2] = ["woo", "blofin"];
/// TS: NO_LEGACY_ADOPTION_VENUES. Their list cannot tell an older build's whole stop from the
/// trader's, so it is taken as the trader's (TEAL-939). On Hyperliquid every own stop carries its
/// tag, and an adopted one would be cancelled to move it (TEAL-1150).
const NO_LEGACY_ADOPTION_VENUES: [&str; 8] = [
    "woofi",
    "kodiakfi",
    "mode",
    "what",
    "woo",
    "blofin",
    "bitunix",
    "hyperliquid",
];

/// TS: AutoStopTradeState (`undefined` is `None` at the call: nothing known, the record stays).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoStopTradeState {
    Open,
    Resting,
    /// Entries work and no position shows, but the side is not proven flat.
    RestingUnproven,
    /// Nothing works and no position shows, but the side is not proven flat.
    IdleUnproven,
    Flat,
}

/// A side's mark in `trade.enforcedRiskAutoStopExcluded`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExclusionMark {
    /// The trader's until it is seen flat (TEAL-600).
    Excluded,
    /// Open at turn-on with its balance unread, so not judged yet: nobody's to take over (TEAL-1035).
    Pending,
}

/// A resident's own whole stop on an Orderly side, as last listed (`follow_rebuilt_slot_stop`).
#[derive(Clone, Debug)]
struct OwnSlotStop {
    id: String,
    trigger: f64,
    /// Its recorded own time.
    since: f64,
    seen_at: f64,
    /// When the lists since stopped showing any whole stop there: a rebuild may be under way.
    left_at: Option<f64>,
    /// Other whole stops listed beside it, by when each joined it; `None` for one already there when this
    /// one was first listed, which is never its rebuild.
    beside: BTreeMap<String, Option<f64>>,
    take_profits: BTreeSet<String>,
    /// When the side's take profits last changed while it rested.
    pair_changed_at: Option<f64>,
}

/// A mark the settings carry, and what the resident holds the side as instead: free of it (seen
/// flat, or judged within its max loss), or excluded (judged past it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SettledMark {
    stored: ExclusionMark,
    held: Option<ExclusionMark>,
}

/// One symbol's marked sides.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExcludedSides {
    pub long: Option<ExclusionMark>,
    pub short: Option<ExclusionMark>,
}

impl ExcludedSides {
    fn get(&self, side: PositionSide) -> Option<ExclusionMark> {
        match side {
            PositionSide::Long => self.long,
            PositionSide::Short => self.short,
        }
    }

    fn set(&mut self, side: PositionSide, mark: Option<ExclusionMark>) {
        match side {
            PositionSide::Long => self.long = mark,
            PositionSide::Short => self.short = mark,
        }
    }
}

/// TS: EnforcedRiskAutoStopExcluded. `BTreeMap` where TS keeps insertion order.
pub type AutoStopExcluded = BTreeMap<String, BTreeMap<String, ExcludedSides>>;

/// One side named for an exclusion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SideRef {
    pub account: String,
    pub symbol: String,
    pub side: PositionSide,
}

/// A read of the server's ownership record the host must run (TS `readServerRecord`'s `reader()`),
/// answered through [`AutoStopState::fold_server_record`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OwnershipRead {
    pub generation: u64,
    pub started_at: f64,
}

#[derive(Clone, Debug, PartialEq)]
struct OwnLeg {
    key: String,
    price: f64,
    seen_at: f64,
    /// `LEGS_PARTIAL`, or [`full_leg_kind`].
    kind: &'static str,
}

#[derive(Clone, Debug, PartialEq)]
struct PlacedAgain {
    symbol: String,
    side: PositionSide,
    price: f64,
    at: f64,
}

/// The store the web host keeps in jotai settings and module memory, as one value.
#[derive(Clone, Debug)]
pub struct AutoStopState {
    /// `trade.enforcedRiskMode`, with defaults applied.
    pub mode: ModeSettings,
    stored: AutoStopOwned,
    page: AutoStopOwned,
    owned: AutoStopOwned,
    /// The resident reconciled these ids from a hold, so a trader claim can veto their ownership.
    reconciled_held_ids: BTreeMap<String, BTreeSet<String>>,
    /// The claims a client took back, by account and id: the time of the claim, which one delivered
    /// copy followed with a newer own record, both on that client's clock.
    claims_taken_back: OwnedTimes,
    pub(super) frozen: Value,
    /// TS: watches (TEAL-1071). The open trades whose records may have to go.
    pub(super) closed_trades: BTreeMap<WatchKey, Watch>,
    pub(super) last_watch: u64,
    /// Rust only (TEAL-1071): the frozen max loss as last delivered, and the sides whose trade there a
    /// resident knows is over, which the settings still carry until a page saves them. Memory only.
    pub(super) delivered_frozen: Value,
    pub(super) ended_trades: BTreeSet<WatchKey>,
    excluded: AutoStopExcluded,
    /// Rust only (TEAL-1039, TEAL-1043): the marks a resident settled itself, which the settings
    /// still carry until a page saves its own word. Memory only.
    settled: BTreeMap<(String, String, &'static str), SettledMark>,
    own_leg_triggers: BTreeMap<String, OwnLeg>,
    /// TS: besideOwnSince. When a whole stop not known as ours was first seen on WOO beside a
    /// working one of ours.
    beside_own_since: BTreeMap<String, f64>,
    /// TS: placedAgain. Stops a take profit's answer named, by account and row id: ours once seen
    /// at the price ours held.
    placed_again: BTreeMap<(String, String), PlacedAgain>,
    /// Rust only (TEAL-1005): a resident's own whole stop on each Orderly side, by `own_slot_key`, as last
    /// listed. Memory only: a pair rebuilt while this box was away reads as the trader's.
    slot_stops: BTreeMap<OwnSlotKey, OwnSlotStop>,
    /// The stop each one followed across a rebuild stood for, by account and id: a trader's claim on
    /// either ends the resident's ownership.
    rebuilt_from: BTreeMap<(String, String), String>,
    first_seen: BTreeMap<String, f64>,
    moved_by_other: BTreeMap<String, f64>,
    has_reader: bool,
    folded_read_started_at: f64,
    read_attempt_at: f64,
    read_in_flight: bool,
    read_generation: u64,
    owned_changes: Vec<AutoStopOwned>,
    reads: Vec<OwnershipRead>,
    /// TS learnedBands (TEAL-643): the nearer band a venue's distance refusal taught each side, in
    /// bps from the reference, by `band_key`. Memory only, like the web's.
    learned_bands: BTreeMap<String, f64>,
    /// Rust only (TEAL-871): a DELEGATED resident's state ([`AutoStopState::resident`]).
    resident: bool,
    /// Rust only: this host saves an ended trade's record itself, so settings read before that land
    /// still carry it ([`AutoStopState::keeps_ended_trades`]).
    settings_lag: bool,
    /// The resident's own stops by `ScopeKey`: the side each was placed on, when it was
    /// remembered, and when it was last seen resting (what the cap keeps the newest of). One id on
    /// two symbols or sides is two stops (#4464 CodeRabbit): a venue's ids may repeat across them.
    scoped: BTreeMap<ScopeKey, (PositionSide, f64, f64)>,
}

fn band_key(account: &str, symbol: &str, side: PositionSide) -> String {
    format!("{account}\u{0}{symbol}\u{0}{}", side_name(side))
}

/// A resident stop's identity: its account, id, symbol and guarded side (`side_name`).
type ScopeKey = (String, String, String, &'static str);

/// Account, symbol and position side.
type OwnSlotKey = (String, String, &'static str);

fn own_slot_key(account: &str, symbol: &str, side: PositionSide) -> OwnSlotKey {
    (account.to_owned(), symbol.to_owned(), side_name(side))
}

fn scope_key(account: &str, id: &str, symbol: &str, side: PositionSide) -> ScopeKey {
    (
        account.to_owned(),
        id.to_owned(),
        symbol.to_owned(),
        side_name(side),
    )
}

/// One of a resident's own stops, as [`AutoStopState::scoped_own_stops`] reads it back.
#[derive(Clone, Debug, PartialEq)]
pub struct ScopedStop {
    pub id: String,
    pub symbol: String,
    pub side: PositionSide,
    pub at: f64,
}

impl ScopedStop {
    /// Its identity without the account: one id on two symbols or sides is two stops.
    pub fn key(&self) -> (String, String, &'static str) {
        (self.id.clone(), self.symbol.clone(), side_name(self.side))
    }
}

pub(super) fn side_name(side: PositionSide) -> &'static str {
    match side {
        PositionSide::Long => "long",
        PositionSide::Short => "short",
    }
}

fn is_stop_type(order: &Order) -> bool {
    matches!(
        order.order_type,
        OrderType::StopLoss | OrderType::TrailingStopLoss
    )
}

fn is_protective_stop(order: &Order) -> bool {
    is_stop_type(order)
        && (order.reduce_only
            || order.close == Some(true)
            || order.amount == 0.0
            || order.parent_id.is_some())
}

/// TS: stopGuardsSide. A sell stop guards a long, in one-way and hedge mode alike.
pub fn stop_guards_side(order: &Order) -> PositionSide {
    match order.side {
        OrderSide::Sell => PositionSide::Long,
        OrderSide::Buy => PositionSide::Short,
    }
}

/// TS: isLossStopFor.
pub fn is_loss_stop_for(order: &Order, symbol: &str, side: PositionSide) -> bool {
    order.symbol == symbol && is_protective_stop(order) && stop_guards_side(order) == side
}

/// Whether a live `order` limits the side's loss, whoever placed it: a loss stop, or a closing
/// trigger order proven to sit on the loss side of `last`. A take profit never does.
pub fn limits_loss(order: &Order, symbol: &str, side: PositionSide, last: Option<f64>) -> bool {
    if matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled) {
        return false;
    }
    is_loss_stop_for(order, symbol, side)
        || order.symbol == symbol
            && order.order_type == OrderType::Conditional
            && stop_guards_side(order) == side
            && (order.reduce_only || order.close == Some(true))
            && stop_trigger_of(order)
                .zip(last)
                .is_some_and(|(at, last)| match side {
                    PositionSide::Long => at < last,
                    PositionSide::Short => at > last,
                })
}

/// TS: stopTriggerOf.
pub fn stop_trigger_of(order: &Order) -> Option<f64> {
    is_positive_finite(order.price).then_some(order.price)
}

/// TS: isFullStop.
pub fn is_full_stop(order: &Order) -> bool {
    order.close == Some(true) || order.amount == 0.0
}

/// TS: keepsFullStopOn.
pub fn keeps_full_stop_on(exchange_name: &str) -> bool {
    FULL_STOP_VENUES.contains(&exchange_name)
        && matches!(
            auto_stop_venue_support(exchange_name),
            AutoStopVenueSupport::Supported {
                stop: AutoStopKind::Whole,
                ..
            }
        )
}

/// TS: gathersOwnStops. Where one whole stop takes the place of all of auto stop loss's own sized ones
/// (TEAL-1205): each buy brings its own. The trader's stops are not in it.
pub fn gathers_own_stops(exchange_name: &str) -> bool {
    exchange_name == "hyperliquid"
}

/// TS: holdsOneWholeStop. Whether a whole stop the trader set holds the side, so auto stop loss
/// leaves it to that stop.
pub fn holds_one_whole_stop(exchange_name: &str) -> bool {
    keeps_full_stop_on(exchange_name) || TRADER_WHOLE_STOP_VENUES.contains(&exchange_name)
}

/// TS: stopTakesFullSlot. Whether a stop sent by itself takes the side's Full slot: a whole one,
/// and on Orderly one of any size.
pub fn stop_takes_full_slot(exchange_name: &str, amount: f64, close: bool) -> bool {
    holds_one_whole_stop(exchange_name)
        && (amount == 0.0 || close || ORDERLY_VENUES.contains(&exchange_name))
}

/// TS: takesWholeStopAlone. On Orderly no whole stop is sent alone, so only an entry brings the
/// side its first one. The engine takes one from TEAL-956; this stays until every hosted server
/// runs it, as an older one marks no stop `standalone` and a trader's reads as an entry's.
pub fn takes_whole_stop_alone(exchange_name: &str) -> bool {
    !ORDERLY_VENUES.contains(&exchange_name)
}

/// TS: UNMARKED_SLOT_VENUES. One whole stop per position, listed at size 0 with no `stopScope`
/// (TEAL-939).
fn is_unmarked_slot_venue(exchange_name: &str) -> bool {
    exchange_name == "bitunix" || TRADER_WHOLE_STOP_VENUES.contains(&exchange_name)
}

/// TS: PAIRED_BY_REPLACEMENT_VENUES.has.
pub fn pairs_by_replacement(exchange_name: &str) -> bool {
    PAIRED_BY_REPLACEMENT_VENUES.contains(&exchange_name)
}

/// TS: entryStopTakesFullSlot. HyroTrader on the fill, Orderly and WOO as soon as it is sent.
pub fn entry_stop_takes_full_slot(exchange_name: &str) -> bool {
    matches!(exchange_name, "hyrotrader" | "woo") || ORDERLY_VENUES.contains(&exchange_name)
}

/// TS: REBUILT_SLOT_VENUES. A take profit joining or leaving can place the side's stop again
/// under a new id: Orderly on either, Bitunix when the take profit alone is cancelled, WOO when
/// one joins. On WOO the price names only a just-sent entry's stop (`is_stop_of_sent_entry`).
fn rebuilds_slot_stop(exchange_name: &str) -> bool {
    matches!(exchange_name, "bitunix" | "woo") || ORDERLY_VENUES.contains(&exchange_name)
}

/// TS: stopRowId. The id a stop's row is listed under: BloFin answers a placement with the pair's
/// `tpslId` and lists its stop as `<tpslId>__stop_loss` (TEAL-939).
pub fn stop_row_id(exchange_name: &str, id: &str) -> String {
    if exchange_name == "blofin" && !id.contains("__") {
        format!("{id}__stop_loss")
    } else {
        id.to_owned()
    }
}

/// TS: splitsSizedStops. WOO's engine splits a sized stop over the max lot into several orders and
/// refuses an amend past it, so its own sized stops on a side count as one stop (TEAL-961).
pub fn splits_sized_stops(exchange_name: &str) -> bool {
    exchange_name == "woo"
}

/// TS: resizesRestingStops. A stop of auto stop loss's own can rest there with a fixed size although the
/// venue has whole-position ones, and may be resized where it rests: Bitget, whose unified accounts get
/// one with the size held when it is sent (TEAL-1535). Its row says which kind rests, never the account
/// type. Proven 2027-01-01: a new size keeps the stop's id, and one larger than the position cannot be
/// moved (25157).
pub fn resizes_resting_stops(exchange_name: &str) -> bool {
    matches!(exchange_name, "bitget" | "bitgetusdc" | "bitgetinverse")
}

/// TS: pairsShareOneSize. Where a stop and a take profit placed together are one order with one size:
/// Bitget (TEAL-1535) and BloFin (TEAL-1571), each proven 2027-01-01.
pub fn pairs_share_one_size(exchange_name: &str) -> bool {
    resizes_resting_stops(exchange_name) || exchange_name == "blofin"
}

/// TS: mayLeaveStopsAfterClose. Where nothing proves that the exchange removes our stops with the position
/// in every mode: BloFin does in hedge mode, and one-way mode is not tried (TEAL-1571). Bitget removes them
/// on a close and a flip (tried 2027-01-01).
pub fn may_leave_stops_after_close(exchange_name: &str) -> bool {
    exchange_name == "blofin"
}

/// TS: sharesSizeWithTarget. Whether `stop` and a take profit that still rests are one order
/// (`<order>__stop_loss` beside `<order>__take_profit`), as an entry can bring them where
/// `pairs_share_one_size`. The take profit is the trader's, and a new size for the stop is its too
/// (TEAL-1535).
pub fn shares_size_with_target(stop: &Order, orders: &[Rc<Order>]) -> bool {
    let Some(native) = stop.id.strip_suffix("__stop_loss") else {
        return false;
    };
    orders.iter().any(|o| {
        o.id.strip_suffix("__take_profit") == Some(native)
            && o.symbol == stop.symbol
            && !matches!(o.status, OrderStatus::Canceled | OrderStatus::Closed)
    })
}

/// TS: replacesSizedStop. A whole stop takes the place of a sized one of ours there: it is placed
/// first, then consolidation cancels the sized one (TEAL-939).
pub fn replaces_sized_stop(exchange_name: &str) -> bool {
    keeps_full_stop_on(exchange_name) || pairs_by_replacement(exchange_name)
}

/// TS: wholeStopReplacesTakeProfit. A whole stop sent now would cancel the trader's whole take
/// profit to place both as a pair, losing it if that fails (TEAL-939).
pub fn whole_stop_replaces_take_profit(
    orders: &[Rc<Order>],
    symbol: &str,
    side: PositionSide,
    exchange_name: &str,
) -> bool {
    pairs_by_replacement(exchange_name)
        && orders.iter().any(|o| {
            o.symbol == symbol
                && o.order_type == OrderType::TakeProfit
                && !matches!(o.status, OrderStatus::Canceled | OrderStatus::Closed)
                && stop_guards_side(o) == side
                && is_full_stop(o)
        })
}

/// TS: fullLegKind.
fn full_leg_kind(exchange_name: &str) -> &'static str {
    if pairs_by_replacement(exchange_name) {
        LEGS_REPLACED
    } else {
        ""
    }
}

/// TS: WORKING_LEG, and the web gate's `LIVE_ROW_STATUSES`.
pub(crate) fn is_working_leg(order: &Order) -> bool {
    matches!(
        order.status,
        OrderStatus::Open | OrderStatus::Creating | OrderStatus::Updating
    )
}

/// JS `.` matches anything but a line terminator.
fn js_dot_all(text: &str) -> bool {
    !text.contains(['\n', '\r', '\u{2028}', '\u{2029}'])
}

/// Byte offsets of `__` in `text` with something after it, where `<text>__sl` would match `__.+__sl`.
fn pair_marks(text: &str) -> impl Iterator<Item = usize> + '_ {
    let bytes = text.as_bytes();
    (0..bytes.len()).filter(move |&at| bytes[at..].starts_with(b"__") && bytes.len() > at + 2)
}

/// The order id of a Bitunix stop named `<order>__<position>__sl` (TS `/^(.+?)__.+__sl$/`).
pub fn shared_order_id_of(id: &str) -> Option<&str> {
    let rest = id.strip_suffix("__sl")?;
    if !js_dot_all(id) {
        return None;
    }
    pair_marks(rest).find(|&at| at > 0).map(|at| &id[..at])
}

/// TS: recordedIdsOf. Bitunix lists a stop as `<order>` alone and as `<order>__<position>__sl`
/// beside a take profit, so it is recorded under both (TEAL-939).
fn recorded_ids_of(id: &str) -> Vec<String> {
    match shared_order_id_of(id) {
        Some(order) => vec![id.to_owned(), order.to_owned()],
        None => vec![id.to_owned()],
    }
}

/// TS: knownIdsOf. The names a stop may have been recorded under. Bitget lists one sharing its order
/// with a take profit as `<order>__stop_loss`, and as `<order>` once that one is gone (TEAL-1540).
fn known_ids_of(id: &str) -> Vec<String> {
    let mut names = recorded_ids_of(id);
    match id.strip_suffix("__stop_loss") {
        Some(order) if !order.is_empty() => names.push(order.to_owned()),
        None if !id.contains("__") => names.push(format!("{id}__stop_loss")),
        _ => {}
    }
    names
}

/// Where a whole stop may be put back by the venue's engine (`may_be_placed_again`): a host notes
/// those stops on every orders change (TS `noteSharedStops`).
pub fn puts_stops_back(exchange_name: &str) -> bool {
    exchange_name == "bitunix" || pairs_by_replacement(exchange_name)
}

/// TS: mayBePlacedAgain. A whole stop the engine may cancel and place again by itself: on Bitunix
/// one sharing its order with a take profit, when only that take profit is cancelled; on WOO and
/// BloFin any, when a take profit joins it (TEAL-939).
pub fn may_be_placed_again(order: &Order, exchange_name: &str) -> bool {
    // TS `/__.+__sl$/`: only what follows the first mark is `.`
    let named = || {
        order
            .id
            .strip_suffix("__sl")
            .is_some_and(|rest| pair_marks(rest).any(|at| js_dot_all(&rest[at + 2..])))
    };
    is_protective_stop(order)
        && is_full_slot_stop(order, exchange_name)
        && (pairs_by_replacement(exchange_name) || (exchange_name == "bitunix" && named()))
}

/// TS: isPositionFullStop.
pub fn is_position_full_stop(order: &Order) -> bool {
    order.extra.as_ref().and_then(|extra| extra.stop_scope) == Some(OrderStopScope::Position)
        && is_full_stop(order)
}

/// TS: isPositionPartialStop. A Bybit Partial, which an entry's attached stop becomes on its fill.
pub fn is_position_partial_stop(order: &Order) -> bool {
    order.extra.as_ref().and_then(|extra| extra.stop_scope) == Some(OrderStopScope::Position)
        && !is_full_stop(order)
        && !order.is_attached()
}

/// TS: isFullSlotStop. OKX lists every trailing stop at size 0 whatever it covers, and takes a
/// whole stop beside it, so there one never is the slot (TEAL-939).
pub fn is_full_slot_stop(order: &Order, exchange_name: &str) -> bool {
    if TRADER_WHOLE_STOP_VENUES.contains(&exchange_name)
        && order.order_type == OrderType::TrailingStopLoss
    {
        return false;
    }
    if entry_stop_takes_full_slot(exchange_name) || is_unmarked_slot_venue(exchange_name) {
        !order.is_attached() && is_full_stop(order)
    } else {
        is_position_full_stop(order)
    }
}

fn same_price_loose(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-9 * math_max(a.abs(), b.abs())
}

fn slot_key(account: &str, symbol: &str, side: PositionSide) -> String {
    format!("{account}|{symbol}|{}", side_name(side))
}

/// TS: autoStopUnavailable. `pretty_name` is `exchangeMetadata[name]?.prettyName`.
pub fn auto_stop_unavailable(exchange_name: &str, pretty_name: Option<&str>) -> Option<String> {
    auto_stop_unavailable_message(
        pretty_name.unwrap_or(exchange_name),
        &auto_stop_venue_support(exchange_name),
    )
}

/// TS: knownLiquidationPrice.
fn known_liquidation_price(value: Option<f64>) -> Option<f64> {
    value.filter(|price| is_positive_finite(*price))
}

/// TS: liquidationPriceOf.
pub fn liquidation_price_of(positions: &[HostPosition], side: PositionSide) -> Option<f64> {
    let row = positions
        .iter()
        .find(|row| row.position.side == side && row.position.contracts != 0.0)?;
    known_liquidation_price(row.liquidation_price)
}

/// TS: byVenueId. Numeric ids by value, else by text.
pub fn by_venue_id(a: &Order, b: &Order) -> Ordering {
    let digits = |id: &str| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit());
    let (x, y) = (a.id.as_str(), b.id.as_str());
    if digits(x) && digits(y) && x.len() != y.len() {
        return x.len().cmp(&y.len());
    }
    utf16_cmp(x, y)
}

/// JS `<` on strings: by UTF-16 code unit.
fn utf16_cmp(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// TS: mayBeUnrecordedAutoStop.
fn may_be_unrecorded_auto_stop(order: &Order, exchange_name: &str) -> bool {
    if order.is_attached() || is_auto_stop_client_order_id(order.client_order_id.as_deref()) {
        return false;
    }
    if !is_loss_stop_for(order, &order.symbol, stop_guards_side(order)) {
        return false;
    }
    // WOO's sized stops too: auto stop loss places its own there untagged (TEAL-939)
    if SLOT_VENUES.contains(&exchange_name)
        || (entry_stop_takes_full_slot(exchange_name) && !splits_sized_stops(exchange_name))
    {
        return is_full_slot_stop(order, exchange_name);
    }
    if exchange_name.starts_with("hyperliquid") {
        return false;
    }
    is_full_stop(order) || order.reduce_only
}

fn object(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(Value::as_object)
}

/// TS: readExcluded, from stored JSON: `true` excludes a side, `'pending'` leaves it unjudged.
pub fn read_auto_stop_excluded(value: &Value) -> AutoStopExcluded {
    let mut out = AutoStopExcluded::new();
    for (account, symbols) in object(Some(value)).into_iter().flatten() {
        let mut row = BTreeMap::new();
        for (symbol, sides) in object(Some(symbols)).into_iter().flatten() {
            let mark = |key: &str| match sides.get(key)? {
                Value::Bool(true) => Some(ExclusionMark::Excluded),
                Value::String(text) if text == "pending" => Some(ExclusionMark::Pending),
                _ => None,
            };
            row.insert(
                symbol.clone(),
                ExcludedSides {
                    long: mark("long"),
                    short: mark("short"),
                },
            );
        }
        out.insert(account.clone(), row);
    }
    out
}

/// One side's record in a stored frozen max loss.
pub(super) fn frozen_record<'a>(
    frozen: &'a Value,
    account: &str,
    symbol: &str,
    side: &str,
) -> Option<&'a Value> {
    object(object(Some(frozen))?.get(account))?
        .get(symbol)?
        .get(side)
}

/// TS: isRestingRecord, on the record itself.
fn is_resting(record: &Value) -> bool {
    record.get("resting") == Some(&Value::Bool(true))
}

impl AutoStopState {
    /// The store as the settings hold it. `owned`, `frozen` and `excluded` are the stored JSON.
    pub fn new(mode: ModeSettings, owned: &Value, frozen: &Value, excluded: &Value) -> Self {
        let stored = read_auto_stop_owned(owned);
        let frozen = if frozen.is_object() {
            frozen.clone()
        } else {
            Value::Object(Map::new())
        };
        AutoStopState {
            mode,
            owned: stored.clone(),
            stored,
            page: AutoStopOwned::default(),
            reconciled_held_ids: BTreeMap::new(),
            claims_taken_back: OwnedTimes::new(),
            delivered_frozen: frozen.clone(),
            frozen,
            closed_trades: BTreeMap::new(),
            last_watch: 0,
            ended_trades: BTreeSet::new(),
            excluded: read_auto_stop_excluded(excluded),
            settled: BTreeMap::new(),
            own_leg_triggers: BTreeMap::new(),
            beside_own_since: BTreeMap::new(),
            placed_again: BTreeMap::new(),
            first_seen: BTreeMap::new(),
            moved_by_other: BTreeMap::new(),
            has_reader: false,
            folded_read_started_at: f64::NEG_INFINITY,
            read_attempt_at: f64::NEG_INFINITY,
            read_in_flight: false,
            read_generation: 0,
            owned_changes: Vec::new(),
            reads: Vec::new(),
            learned_bands: BTreeMap::new(),
            resident: false,
            settings_lag: false,
            scoped: BTreeMap::new(),
            slot_stops: BTreeMap::new(),
            rebuilt_from: BTreeMap::new(),
        }
    }

    /// Rust only (TEAL-871): the state of a host that shares the account with a trader placing
    /// stops of their own (the DELEGATED resident). An id it remembers on a symbol's side owns no
    /// order elsewhere (venue ids need not be unique across symbols), and it adopts no stop by its
    /// shape or price: no older build's whole stop, no leg after its fill.
    pub fn resident(self) -> Self {
        AutoStopState {
            resident: true,
            settings_lag: true,
            ..self
        }
    }

    /// For a host whose settings reads lag its own writes (the CLI): a trade it knows ended stays ended
    /// while a read still carries its record (TEAL-1071), without a resident's ownership rules.
    pub fn keeps_ended_trades(self) -> Self {
        AutoStopState {
            settings_lag: true,
            ..self
        }
    }

    /// The stored frozen max loss changed (`trade.enforcedRiskAutoStopFrozen`): replaced whole, but for a
    /// record a resident knows ended, which these settings only still carry (TEAL-1071), and one it froze
    /// itself, which they never had: it cannot save, so a delivery without it is no word on that trade.
    /// Set `mode` first: Auto SL off ends every one.
    pub fn set_frozen_max_loss(&mut self, frozen: &Value) {
        let frozen = if frozen.is_object() {
            frozen.clone()
        } else {
            Value::Object(Map::new())
        };
        let ours = std::mem::replace(&mut self.frozen, frozen.clone());
        let before = std::mem::replace(&mut self.delivered_frozen, frozen);
        for key in std::mem::take(&mut self.ended_trades) {
            let (account, symbol, side) = &key;
            let delivered = frozen_record(&self.frozen, account, symbol, side);
            if delivered.is_some() && delivered == frozen_record(&before, account, symbol, side) {
                let held = frozen_record(&ours, account, symbol, side).cloned();
                self.write_frozen(account, symbol, side, held);
                self.ended_trades.insert(key);
            }
        }
        if self.resident && self.mode.enabled && self.mode.auto_stop_loss {
            self.keep_own_frozen(&ours, &before);
        }
    }

    /// Puts back each open trade's record in `ours` that neither the settings `before` nor those now have.
    fn keep_own_frozen(&mut self, ours: &Value, before: &Value) {
        for (account, symbols) in object(Some(ours)).into_iter().flatten() {
            for (symbol, sides) in object(Some(symbols)).into_iter().flatten() {
                for side in ["long", "short"] {
                    let Some(record) = sides.get(side).filter(|record| !is_resting(record)) else {
                        continue;
                    };
                    let stated =
                        |settings| frozen_record(settings, account, symbol, side).is_some();
                    if !stated(before) && !stated(&self.delivered_frozen) {
                        self.write_frozen(account, symbol, side, Some(record.clone()));
                    }
                }
            }
        }
    }

    /// The stored exclusions changed (`trade.enforcedRiskAutoStopExcluded`, TEAL-600): replaced whole,
    /// but for the marks a resident settled since, which these settings only still carry.
    /// Set `mode` first: off ends every mark, so one that follows is a new turn-on's.
    pub fn set_auto_stop_excluded(&mut self, excluded: &Value) {
        self.excluded = read_auto_stop_excluded(excluded);
        let settled = std::mem::take(&mut self.settled);
        if !self.mode.enabled || !self.mode.auto_stop_loss {
            return;
        }
        for ((account, symbol, side), mark) in settled {
            let guarded = match side {
                "long" => PositionSide::Long,
                _ => PositionSide::Short,
            };
            // another mark there, or none, is the settings' newer word
            if self.exclusion_mark(&account, &symbol, guarded) == Some(mark.stored) {
                self.put_exclusion_mark(&account, &symbol, guarded, mark.held);
                self.settled.insert((account, symbol, side), mark);
            }
        }
    }

    /// The settings' ownership record changed (a profile load): page memory still merges over it.
    pub fn set_stored_owned(&mut self, value: &Value) {
        self.stored = read_auto_stop_owned(value);
        self.owned = merge_auto_stop_owned(&self.stored, &self.page).unwrap_or_default();
    }

    /// Merge another copy of the resident account's shared ownership record.
    pub fn merge_stored_owned(&mut self, value: &Value, account: &str) {
        let incoming = read_auto_stop_owned_for(value, Some(account));
        self.stored = merge_auto_stop_owned(&self.stored, &incoming).unwrap_or_default();
        self.owned = merge_auto_stop_owned(&self.stored, &self.page).unwrap_or_default();
        self.note_claims_taken_back(&incoming, account);
    }

    /// A page whose trader's stop was refused owns the id again after its claim. Only one copy's two
    /// times are compared: across copies an own record may predate the claim on another clock.
    fn note_claims_taken_back(&mut self, incoming: &AutoStopOwned, account: &str) {
        let claims = incoming.disowned.iter().filter_map(|all| all.get(account));
        let taken_back = self
            .claims_taken_back
            .entry(account.to_owned())
            .or_default();
        for (id, claimed) in claims.flatten() {
            if recorded_at(incoming, OwnedMap::Ids, account, id).is_some_and(|own| own > *claimed) {
                let last = taken_back.entry(id.clone()).or_insert(*claimed);
                *last = math_max(*last, *claimed);
            }
        }
        taken_back
            .retain(|id, _| recorded_at(&self.owned, OwnedMap::Disowned, account, id).is_some());
    }

    /// The trader claimed the id and no client took that claim back.
    fn is_claimed(&self, account: &str, id: &str) -> bool {
        let taken_back = self
            .claims_taken_back
            .get(account)
            .and_then(|claims| claims.get(id));
        recorded_at(&self.owned, OwnedMap::Disowned, account, id)
            .is_some_and(|claimed| taken_back.is_none_or(|back| claimed > *back))
    }

    /// The record every ownership read sees (TS `readOwned`).
    pub fn owned(&self) -> &AutoStopOwned {
        &self.owned
    }

    /// The frozen max loss record as stored (`trade.enforcedRiskAutoStopFrozen`).
    pub fn frozen(&self) -> &Value {
        &self.frozen
    }

    /// The exclusions as stored (`trade.enforcedRiskAutoStopExcluded`).
    pub fn excluded(&self) -> &AutoStopExcluded {
        &self.excluded
    }

    /// TS `writer(change)`: each change of the record since the last drain, for the server.
    pub fn take_owned_changes(&mut self) -> Vec<AutoStopOwned> {
        std::mem::take(&mut self.owned_changes)
    }

    /// TS `reader()`: the server reads now due, each answered by `fold_server_record`.
    pub fn take_ownership_reads(&mut self) -> Vec<OwnershipRead> {
        std::mem::take(&mut self.reads)
    }

    /// TS: autoStopSettingOn.
    pub fn auto_stop_setting_on(&self, account: &str) -> bool {
        self.mode.auto_stop_loss
            && matches!(
                resolve_enforced_risk_account(&self.mode, account),
                AccountPolicy::Enforced(_)
            )
    }

    /// TS: autoStopActive.
    pub fn auto_stop_active(
        &self,
        account: &str,
        market: Option<&Market>,
        exchange_name: &str,
    ) -> bool {
        market.is_some_and(|m| m.is_spot != Some(true) && m.option.is_none())
            && self.auto_stop_setting_on(account)
            && matches!(
                auto_stop_venue_support(exchange_name),
                AutoStopVenueSupport::Supported { .. }
            )
    }

    fn write_owned(&mut self, change: AutoStopOwned) {
        let next = merge_auto_stop_owned(&self.owned, &change).unwrap_or_default();
        self.page = next.clone();
        self.stored = next.clone();
        self.owned = next;
        self.owned_changes.push(change);
    }

    fn record_ids(&mut self, map: OwnedMap, account: &str, ids: &[String], at: f64) {
        if ids.is_empty() {
            return;
        }
        let record = &self.owned;
        let empty = BTreeMap::new();
        let times = record
            .map(map)
            .and_then(|accounts| accounts.get(account))
            .unwrap_or(&empty);
        // an own record lands after any disown of the id, even in the same millisecond
        let at_for = |id: &str| match map {
            OwnedMap::Ids => math_max(
                at,
                recorded_at(record, OwnedMap::Disowned, account, id).unwrap_or(f64::NEG_INFINITY)
                    + 1.0,
            ),
            _ => at,
        };
        let next: Vec<(String, f64)> = ids.iter().map(|id| (id.clone(), at_for(id))).collect();
        if next
            .iter()
            .all(|(id, time)| times.get(id).copied().unwrap_or(f64::NEG_INFINITY) >= *time)
        {
            return;
        }
        let mut accounts = OwnedTimes::new();
        accounts.insert(account.to_owned(), next.into_iter().collect());
        let mut change = AutoStopOwned::default();
        match map {
            OwnedMap::Ids => change.ids = Some(accounts),
            OwnedMap::Disowned => change.disowned = Some(accounts),
            OwnedMap::Entries => change.entries = Some(accounts),
            OwnedMap::Legs => change.legs = Some(accounts),
        }
        self.write_owned(change);
    }

    /// TS: rememberOwnAutoStop. TS default: `at` `Date.now()`.
    pub fn remember_own_auto_stop(&mut self, id: &str, account: &str, now: f64) {
        self.record_ids(OwnedMap::Ids, account, &recorded_ids_of(id), now);
    }

    /// Rust only (TEAL-871): `remember_own_auto_stop` for a stop placed on `symbol`'s `side`.
    pub fn remember_own_auto_stop_on(
        &mut self,
        id: &str,
        account: &str,
        symbol: &str,
        side: PositionSide,
        now: f64,
    ) {
        if self.resident {
            self.scoped
                .insert(scope_key(account, id, symbol, side), (side, now, now));
            // as many as the record keeps: an older id falls back to the account-wide record
            loop {
                let mine = || self.scoped.iter().filter(|(key, _)| key.0 == account);
                if mine().count() <= MAX_RECORDED_PER_ACCOUNT {
                    break;
                }
                let oldest = mine()
                    .min_by(|(_, a), (_, b)| a.2.total_cmp(&b.2))
                    .map(|(key, _)| key.clone());
                if let Some(key) = oldest {
                    self.scoped.remove(&key);
                }
            }
        }
        self.remember_own_auto_stop(id, account, now);
    }

    /// Rust only (TEAL-871): the resident's own stops on `account`, less any the trader has taken since.
    pub fn scoped_own_stops<'a>(
        &'a self,
        account: &'a str,
    ) -> impl Iterator<Item = ScopedStop> + 'a {
        self.scoped
            .iter()
            .filter(move |((on, id, ..), (_, at, _))| {
                on == account && !self.trader_took(account, id, *at)
            })
            .map(|((_, id, symbol, _), (side, at, _))| ScopedStop {
                id: id.clone(),
                symbol: symbol.clone(),
                side: *side,
                at: *at,
            })
    }

    /// Rust only (TEAL-656): whether the trader took `id`, the resident's own since `at`, after that,
    /// or at any time for one read back from a hold (`reconcile_held_auto_stop`).
    pub fn trader_took(&self, account: &str, id: &str, at: f64) -> bool {
        self.took(account, id, at) || self.trader_took_original(account, id)
    }

    fn took(&self, account: &str, id: &str, at: f64) -> bool {
        if self.claimed_after_hold(account, id) {
            return true;
        }
        let own = self
            .newest_recorded(OwnedMap::Ids, account, id)
            .map_or(at, |own| math_max(own, at));
        self.newest_recorded(OwnedMap::Disowned, account, id)
            .is_some_and(|disowned| disowned > own)
    }

    /// Whether the trader took a stop that `id` stood for before Orderly rebuilt it (TEAL-1005).
    fn trader_took_original(&self, account: &str, id: &str) -> bool {
        let mut visited = BTreeSet::from([id]);
        let mut next = self.rebuilt_original(account, id);
        // an id met twice ends the walk
        while let Some(original) = next.filter(|original| visited.insert(*original)) {
            if self.took(account, original, f64::NEG_INFINITY) {
                return true;
            }
            next = self.rebuilt_original(account, original);
        }
        false
    }

    /// The stop that `id` replaced when Orderly rebuilt its pair (TEAL-1005).
    pub fn rebuilt_original(&self, account: &str, id: &str) -> Option<&str> {
        self.rebuilt_from
            .get(&(account.to_owned(), id.to_owned()))
            .map(String::as_str)
    }

    /// How long a side whose own whole stop left an Orderly list, with none in its place, still waits for
    /// the venue to finish a rebuild: `wait` at most, then a first stop is placed all the same.
    pub fn rebuild_wait_left(
        &self,
        account: &str,
        symbol: &str,
        side: PositionSide,
        wait: f64,
        now: f64,
    ) -> f64 {
        let last = self.slot_stops.get(&own_slot_key(account, symbol, side));
        let left = last
            .and_then(|last| last.left_at)
            .map_or(0.0, |left_at| left_at + wait - now);
        // a clock set back cannot stretch the wait
        if left <= wait {
            math_max(left, 0.0)
        } else {
            0.0
        }
    }

    /// Forgets the own whole stop of each side of `account` that `shown` holds no position on: its trade
    /// ended, and no pass looks at a symbol with nothing left on it.
    pub fn forget_ended_slot_stops(
        &mut self,
        account: &str,
        shown: &dyn Fn(&str, PositionSide) -> bool,
    ) {
        self.slot_stops.retain(|(of, symbol, side), _| {
            let side = match *side {
                "short" => PositionSide::Short,
                _ => PositionSide::Long,
            };
            of != account || shown(symbol, side)
        });
    }

    /// Forgets the side's own whole stop: another trade is open there.
    pub fn forget_slot_stop(&mut self, account: &str, symbol: &str, side: PositionSide) {
        self.slot_stops.remove(&own_slot_key(account, symbol, side));
    }

    /// Whether a resident knew `order` as its own before seeing it on the side: it placed it, restored
    /// it, or was delivered its id. Such a stop is not one it takes over (TEAL-1036).
    pub fn resident_knows_own(&self, account: &str, order: &Order) -> bool {
        self.resident
            && (self.scoped.contains_key(&scope_key(
                account,
                &order.id,
                &order.symbol,
                stop_guards_side(order),
            )) || known_ids_of(&order.id)
                .iter()
                .any(|name| recorded_at(&self.stored, OwnedMap::Ids, account, name).is_some()))
    }

    /// Rust only (TEAL-1005): Orderly rebuilds a position's whole stop under a new id when a take
    /// profit joins or leaves its pair, and no answer names it to the resident. That stop is the
    /// resident's own when all of this holds; anything less leaves it the trader's:
    /// - the resident's own stop was listed on this symbol and side at this trigger, and is gone;
    /// - this is the only whole stop there now, and was not there before the resident's own (the venue may
    ///   list the new one before the old one leaves);
    /// - the pair's take profit changed with it, which is what makes Orderly rebuild a pair;
    /// - it shows within `OWNERSHIP_GIVE_UP_MS` in the same open trade, and nobody claimed either.
    ///
    /// A list out of date (`current` false) or a side not proven open settles nothing; one showing no whole
    /// stop there only starts the wait of `rebuild_wait_left`.
    #[allow(clippy::too_many_arguments)] // the view's own fields
    pub fn follow_rebuilt_slot_stop(
        &mut self,
        account: &str,
        exchange_name: &str,
        orders: &[Rc<Order>],
        symbol: &str,
        side: PositionSide,
        open: Option<bool>,
        current: bool,
        now: f64,
    ) {
        if !self.resident || !ORDERLY_VENUES.contains(&exchange_name) {
            return;
        }
        let key = own_slot_key(account, symbol, side);
        if open == Some(false) {
            self.slot_stops.remove(&key);
            return;
        }
        let listed: Vec<&Rc<Order>> = orders
            .iter()
            .filter(|o| {
                is_working_leg(o)
                    && is_loss_stop_for(o, symbol, side)
                    && is_full_slot_stop(o, exchange_name)
            })
            .collect();
        if !current || open.is_none() {
            if let Some(last) = self.slot_stops.get_mut(&key) {
                last.left_at = listed.is_empty().then(|| last.left_at.unwrap_or(now));
            }
            return;
        }
        let take_profits: BTreeSet<String> = orders
            .iter()
            .filter(|o| {
                o.symbol == symbol
                    && o.order_type == OrderType::TakeProfit
                    && !matches!(o.status, OrderStatus::Canceled | OrderStatus::Closed)
                    && stop_guards_side(o) == side
                    && is_full_stop(o)
            })
            .map(|o| o.id.clone())
            .collect();
        let last = self.slot_stops.remove(&key);
        let own = listed
            .iter()
            .find(|o| self.owns_auto_stop(o, orders, account, now));
        if let Some(own) = own {
            let Some(trigger) = stop_trigger_of(own) else {
                return;
            };
            let last = last.filter(|last| last.id == own.id);
            let pair_changed_at = last.as_ref().and_then(|last| {
                if last.take_profits == take_profits {
                    last.pair_changed_at
                } else {
                    Some(now)
                }
            });
            let joined = |id: &str| {
                let last = last.as_ref()?;
                last.beside.get(id).copied().unwrap_or(Some(now))
            };
            let beside = listed.iter().filter(|o| o.id != own.id);
            let beside = beside.map(|o| (o.id.clone(), joined(&o.id))).collect();
            let since = self
                .newest_recorded(OwnedMap::Ids, account, &own.id)
                .or(last.as_ref().map(|last| last.since))
                .unwrap_or(now);
            self.slot_stops.insert(
                key,
                OwnSlotStop {
                    id: own.id.clone(),
                    trigger,
                    since,
                    seen_at: now,
                    left_at: None,
                    beside,
                    take_profits,
                    pair_changed_at,
                },
            );
            return;
        }
        let Some(mut last) = last.filter(|last| now - last.seen_at < OWNERSHIP_GIVE_UP_MS) else {
            return;
        };
        last.left_at = listed.is_empty().then(|| last.left_at.unwrap_or(now));
        let rebuilt = match listed.as_slice() {
            [] => {
                self.slot_stops.insert(key, last);
                return;
            }
            [rebuilt] => rebuilt,
            _ => return,
        };
        let joined = last.beside.get(&rebuilt.id);
        let same_stop = rebuilt.id != last.id
            && joined.is_none_or(|at| at.is_some_and(|at| now - at < OWNERSHIP_GIVE_UP_MS))
            && rebuilt
                .client_order_id
                .as_deref()
                .is_none_or(|id| id.is_empty())
            && stop_trigger_of(rebuilt).is_some_and(|at| same_price_loose(at, last.trigger))
            && self.recorded_ownership(account, rebuilt).is_none()
            && !self.trader_took(account, &last.id, last.since);
        if !same_stop {
            return;
        }
        let pair_changed = take_profits != last.take_profits
            || last
                .pair_changed_at
                .is_some_and(|at| now - at < OWNERSHIP_GIVE_UP_MS);
        if !pair_changed {
            // the take profit's row may come in a later frame
            self.slot_stops.insert(key, last);
            return;
        }
        // as a hold read back: a trader's claim on the new id wins whatever its time (TEAL-931)
        self.reconcile_held_auto_stop(&rebuilt.id, account, (symbol, side), last.since);
        self.rebuilt_from
            .insert((account.to_owned(), rebuilt.id.clone()), last.id);
        let owned = &self.owned;
        self.rebuilt_from
            .retain(|(account, id), _| recorded_at(owned, OwnedMap::Ids, account, id).is_some());
        self.follow_rebuilt_slot_stop(
            account,
            exchange_name,
            orders,
            symbol,
            side,
            open,
            current,
            now,
        );
    }

    /// A trader's claim on a stop read back from a hold, whatever its time (TEAL-931).
    fn claimed_after_hold(&self, account: &str, id: &str) -> bool {
        let names = recorded_ids_of(id);
        names.iter().any(|name| self.is_claimed(account, name))
            && self
                .reconciled_held_ids
                .get(account)
                .is_some_and(|reconciled| names.iter().any(|name| reconciled.contains(name)))
    }

    /// The latest time `map` records `id` at, under any of its names (TEAL-959, TEAL-1540).
    fn newest_recorded(&self, map: OwnedMap, account: &str, id: &str) -> Option<f64> {
        known_ids_of(id)
            .iter()
            .filter_map(|name| recorded_at(&self.owned, map, account, name))
            .reduce(math_max)
    }

    /// Rust only (TEAL-931): reconcile an unresolved resident placement on `symbol`'s `side`. A
    /// held venue id alone cannot tell the original placement from a reused slot. Keep that fact
    /// after releasing the hold so a trader claim, before or after, vetoes its ownership whatever
    /// the browser's clock says, under either of a Bitunix stop's names (TEAL-959).
    pub fn reconcile_held_auto_stop(
        &mut self,
        id: &str,
        account: &str,
        (symbol, side): (&str, PositionSide),
        now: f64,
    ) {
        let names = recorded_ids_of(id);
        if !names.iter().any(|name| self.is_claimed(account, name)) {
            self.remember_own_auto_stop_on(id, account, symbol, side, now);
        }

        let reconciled = self
            .reconciled_held_ids
            .entry(account.to_owned())
            .or_default();
        reconciled.extend(names);
        // Keep the provenance while either record knows this id. A delayed ownership copy
        // can arrive after a claim prevented the hold from recording ownership here.
        reconciled.retain(|name| {
            recorded_at(&self.owned, OwnedMap::Ids, account, name).is_some()
                || recorded_at(&self.owned, OwnedMap::Disowned, account, name).is_some()
        });
    }

    /// TS: keepOwnAutoStopsRecorded. Own stops still resting stay among the newest recorded ids.
    pub fn keep_own_auto_stops_recorded(&mut self, account: &str, stops: &[Rc<Order>], now: f64) {
        // Rust only (#4464 review A6): a resident stop still resting stays among the newest scoped
        for stop in stops {
            let key = scope_key(account, &stop.id, &stop.symbol, stop_guards_side(stop));
            if let Some(scope) = self.scoped.get_mut(&key) {
                scope.2 = now;
            }
        }
        let Some(times) = self.owned.ids.as_ref().and_then(|ids| ids.get(account)) else {
            return;
        };
        let recorded: Vec<String> = stops
            .iter()
            .flat_map(|o| known_ids_of(&o.id))
            .filter(|id| times.contains_key(id))
            .collect();
        if recorded.is_empty() {
            return;
        }
        let mut newest: Vec<f64> = times.values().copied().collect();
        newest.sort_by(|a, b| crate::core::js_comparator_order(b - a));
        let cutoff = newest
            .get(MAX_RECORDED_PER_ACCOUNT / 2 - 1)
            .copied()
            .unwrap_or(f64::NEG_INFINITY);
        let aging: Vec<String> = recorded
            .into_iter()
            .filter(|id| times[id] < cutoff)
            .collect();
        if !aging.is_empty() {
            self.record_ids(OwnedMap::Ids, account, &aging, now);
        }
    }

    /// TS: disownAutoStops.
    pub fn disown_auto_stops(&mut self, ids: &[String], account: &str, now: f64) {
        let names: Vec<String> = ids.iter().flat_map(|id| recorded_ids_of(id)).collect();
        self.record_ids(OwnedMap::Disowned, account, &names, now);
    }

    /// Rust only (TEAL-931): a trader's whole stop that took `id`'s slot at `taken_at` proved to have
    /// done nothing, so the resident's own stop still rests there. This box's note of the taking goes,
    /// or it would veto the stop for good; a claim the trader's client recorded stays.
    pub fn reown_after_refused_take(
        &mut self,
        id: &str,
        account: &str,
        (symbol, side): (&str, PositionSide),
        taken_at: f64,
        now: f64,
    ) {
        for record in [&mut self.stored, &mut self.page, &mut self.owned] {
            let disowned = record.disowned.as_mut();
            if let Some(times) = disowned.and_then(|accounts| accounts.get_mut(account)) {
                for name in recorded_ids_of(id) {
                    if times.get(&name) == Some(&taken_at) {
                        times.remove(&name);
                    }
                }
            }
        }
        self.remember_own_auto_stop_on(id, account, symbol, side, now);
    }

    /// TS: rememberOwnAutoStopEntries.
    pub fn remember_own_auto_stop_entries(&mut self, ids: &[String], account: &str, now: f64) {
        self.record_ids(OwnedMap::Entries, account, ids, now);
    }

    /// TS: rememberOwnAutoStopLeg. The Full row where an entry's stop takes the slot, or on Bybit
    /// the Partial a `restless` entry leaves (TEAL-692). TS default: `restless` false.
    #[allow(clippy::too_many_arguments)] // the TS signature
    pub fn remember_own_auto_stop_leg(
        &mut self,
        account: &str,
        exchange_name: &str,
        symbol: &str,
        side: PositionSide,
        trigger: f64,
        restless: bool,
        now: f64,
    ) {
        if !trigger.is_finite() {
            return;
        }
        let trigger = js_number_string(trigger);
        let prefix = format!("{symbol}|{}|", side_name(side));
        // past a flat mark written on a clock that runs ahead, or the leg would be forgotten as it is recorded
        let flat_at = self.leg_at(account, &format!("{prefix}{LEGS_FLAT}"));
        let at = math_max(now, flat_at + 1.0);
        if entry_stop_takes_full_slot(exchange_name) {
            let leg = format!("{prefix}{}{trigger}", full_leg_kind(exchange_name));
            self.record_ids(OwnedMap::Legs, account, &[leg], at);
            // read only where the stop's id is not known from the send; this clock's own time (TEAL-940)
            if ORDERLY_VENUES.contains(&exchange_name) || pairs_by_replacement(exchange_name) {
                let sent = format!("{prefix}{LEGS_SENT}|{trigger}");
                self.record_ids(OwnedMap::Legs, account, &[sent], now);
            }
        } else if restless && SLOT_VENUES.contains(&exchange_name) {
            let partial = format!("{prefix}{LEGS_PARTIAL}|{trigger}");
            self.record_ids(OwnedMap::Legs, account, &[partial], at);
        }
    }

    /// The account's recorded `legs`.
    fn legs_of(&self, account: &str) -> BTreeMap<String, f64> {
        self.owned
            .legs
            .as_ref()
            .and_then(|legs| legs.get(account))
            .cloned()
            .unwrap_or_default()
    }

    /// When the account's `legs` recorded `key`, or -Infinity.
    fn leg_at(&self, account: &str, key: &str) -> f64 {
        self.owned
            .legs
            .as_ref()
            .and_then(|legs| legs.get(account))
            .and_then(|legs| legs.get(key))
            .copied()
            .unwrap_or(f64::NEG_INFINITY)
    }

    /// TS: recordedOwnership. True ours, false the trader's, `None` never recorded. A resident's
    /// id remembered on another symbol or side records nothing of `order` (TEAL-871).
    fn recorded_ownership(&self, account: &str, order: &Order) -> Option<bool> {
        let id = order.id.as_str();
        let here = scope_key(account, id, &order.symbol, stop_guards_side(order));
        let elsewhere = !self.scoped.contains_key(&here)
            && self
                .scoped
                .keys()
                .any(|(on, scoped, ..)| on == account && scoped == id);
        let disowned = self.newest_recorded(OwnedMap::Disowned, account, id);
        // an id scoped elsewhere owns nothing here, but a disown of it still stands (#4464 review)
        if elsewhere {
            return disowned.map(|_| false);
        }
        if self.claimed_after_hold(account, id) {
            return Some(false);
        }
        let own = self.newest_recorded(OwnedMap::Ids, account, id);
        if own.is_none() && disowned.is_none() {
            return None;
        }
        if self.trader_took_original(account, id) {
            return Some(false);
        }
        Some(own.is_some_and(|own| disowned.is_none_or(|disowned| own > disowned)))
    }

    /// TS: isOwnEntry.
    pub(crate) fn is_own_entry(&self, entry: &Order, account: &str) -> bool {
        is_auto_stop_client_order_id(entry.client_order_id.as_deref())
            || recorded_at(&self.owned, OwnedMap::Entries, account, &entry.id).is_some()
    }

    /// TS: noteOwnAttachedLegs. TS default: `now` `Date.now()`.
    // ports JS `!(a > b)`, which NaN satisfies
    #[allow(clippy::neg_cmp_op_on_partial_ord)]
    pub fn note_own_attached_legs(
        &mut self,
        account: &str,
        exchange_name: &str,
        orders: &[Rc<Order>],
        now: f64,
    ) {
        for order in orders {
            let Some(parent_id) = &order.parent_id else {
                continue;
            };
            if *parent_id == order.id || !is_stop_type(order) {
                continue;
            }
            let entry = orders.iter().find(|o| o.id == *parent_id);
            let price = stop_trigger_of(order);
            let (Some(entry), Some(price)) = (entry, price) else {
                continue;
            };
            if !self.is_own_entry(entry, account) {
                continue;
            }
            let key = slot_key(account, &order.symbol, stop_guards_side(order));
            self.own_leg_triggers.insert(
                format!("{account}|{}", order.id),
                OwnLeg {
                    key,
                    price,
                    seen_at: now,
                    kind: if entry_stop_takes_full_slot(exchange_name) {
                        full_leg_kind(exchange_name)
                    } else {
                        LEGS_PARTIAL
                    },
                },
            );
        }
        self.own_leg_triggers
            .retain(|_, leg| !(now - leg.seen_at > OWN_LEG_MEMORY_MS));
    }

    /// TS: isOwnLegAfterFill. TS default: `now` `Date.now()`.
    fn is_own_leg_after_fill(&self, order: &Order, account: &str, now: f64) -> bool {
        if self.resident
            || order
                .client_order_id
                .as_deref()
                .is_some_and(|id| !id.is_empty())
            || order.is_attached()
        {
            return false;
        }
        let partial = order.extra.as_ref().and_then(|extra| extra.stop_scope)
            == Some(OrderStopScope::Position)
            && !is_full_stop(order);
        if !partial && !is_full_stop(order) {
            return false;
        }
        let Some(price) = stop_trigger_of(order) else {
            return false;
        };
        let side = stop_guards_side(order);
        let key = slot_key(account, &order.symbol, side);
        let leg_kind = if partial { LEGS_PARTIAL } else { "" };
        if self
            .own_leg_triggers
            .values()
            .any(|leg| leg.key == key && leg.kind == leg_kind && same_price_loose(leg.price, price))
        {
            return true;
        }
        let prefix = format!("{}|{}|", order.symbol, side_name(side));
        let Some(legs) = self.owned.legs.as_ref().and_then(|legs| legs.get(account)) else {
            return false;
        };
        let flat_at = legs
            .get(&format!("{prefix}{LEGS_FLAT}"))
            .copied()
            .unwrap_or(f64::NEG_INFINITY);
        // a Partial is owned only by a Partial leg and a Full row only by a Full one: the other reads as NaN
        let kind = if partial {
            format!("{prefix}{LEGS_PARTIAL}|")
        } else {
            prefix.clone()
        };
        legs.iter().any(|(leg, at)| {
            let Some(trigger) = leg.strip_prefix(&kind) else {
                return false;
            };
            if now - at > OWN_LEG_MEMORY_MS || *at <= flat_at {
                return false;
            }
            // a sent entry's price whose stop was not seen there within the wait is the trader's
            let since = if partial {
                None
            } else {
                unshown_since(legs, &prefix, trigger)
            };
            since.is_none_or(|since| within_send_wait(since, now))
                && same_price_loose(js_number(trigger), price)
        })
    }

    /// TS: isStopOfSentEntry. The whole stop an own WOO entry was just sent with, whose id no
    /// answer names: at the sent price, within the send's wait, and only until a stop of ours was
    /// seen there. Any other stop at that price is the trader's (TEAL-645, TEAL-939).
    fn is_stop_of_sent_entry(
        &mut self,
        order: &Order,
        account: &str,
        orders: &[Rc<Order>],
        now: f64,
    ) -> bool {
        let tagged = order
            .client_order_id
            .as_deref()
            .is_some_and(|id| !id.is_empty());
        let Some(price) = stop_trigger_of(order).filter(|_| !tagged && !self.resident) else {
            return false;
        };
        let id = format!("{account}|{}", order.id);
        let side = stop_guards_side(order);
        let beside_own = orders.iter().any(|o| {
            o.id != order.id
                && is_working_leg(o)
                && !self.is_resting_entry_stop(o, orders, account)
                && is_loss_stop_for(o, &order.symbol, side)
                && self.owns_auto_stop(o, orders, account, now)
        });
        if beside_own {
            self.beside_own_since.entry(id).or_insert(now);
            return false;
        }
        if self
            .beside_own_since
            .get(&id)
            .is_some_and(|since| now - since > REPLACEMENT_OVERLAP_MS)
        {
            return false;
        }
        let prefix = format!("{}|{}|", order.symbol, side_name(side));
        let replaced = format!("{prefix}{LEGS_REPLACED}");
        let legs = self.legs_of(account);
        let flat_at = self.leg_at(account, &format!("{prefix}{LEGS_FLAT}"));
        legs.iter().any(|(leg, at)| {
            let Some(sent) = leg.strip_prefix(&replaced) else {
                return false;
            };
            *at > flat_at
                && unshown_since(&legs, &prefix, sent)
                    .is_some_and(|sent_at| within_send_wait(sent_at, now))
                && same_price_loose(js_number(sent), price)
        })
    }

    /// TS: forgetOwnAutoStopLegs. TS default: `at` `Date.now()`.
    pub fn forget_own_auto_stop_legs(
        &mut self,
        account: &str,
        exchange_name: &str,
        symbol: &str,
        side: PositionSide,
        at: f64,
    ) {
        if !entry_stop_takes_full_slot(exchange_name)
            && !SLOT_VENUES.contains(&exchange_name)
            && !rebuilds_slot_stop(exchange_name)
        {
            return;
        }
        let prefix = format!("{symbol}|{}|", side_name(side));
        let flat_key = format!("{prefix}{LEGS_FLAT}");
        let flat_at = self.leg_at(account, &flat_key);
        let live: Vec<f64> = self
            .legs_of(account)
            .into_iter()
            .filter(|(leg, time)| {
                leg.starts_with(&prefix)
                    && !leg.ends_with(&format!("|{LEGS_FLAT}"))
                    && !is_leg_marker(leg, &prefix)
                    && *time > flat_at
            })
            .map(|(_, time)| time)
            .collect();
        // a leg another device recorded on a clock that runs ahead is forgotten too (TEAL-940)
        if !live.is_empty() {
            let at = live.into_iter().fold(at, math_max);
            self.record_ids(OwnedMap::Legs, account, &[flat_key], at);
        }
    }

    /// TS: adoptOwnLegsAfterFill. TS's `Date.now()` reads are `now`.
    // ports JS `!(a > b)`, which NaN satisfies
    #[allow(clippy::neg_cmp_op_on_partial_ord)]
    pub fn adopt_own_legs_after_fill(
        &mut self,
        account: &str,
        exchange_name: &str,
        orders: &[Rc<Order>],
        now: f64,
    ) {
        let entry_slot =
            entry_stop_takes_full_slot(exchange_name) || rebuilds_slot_stop(exchange_name);
        if !entry_slot && !SLOT_VENUES.contains(&exchange_name) {
            return;
        }
        let replaces = pairs_by_replacement(exchange_name);
        self.beside_own_since
            .retain(|_, since| !(now - *since > OWN_LEG_MEMORY_MS));
        for order in orders {
            if !is_stop_type(order) || self.recorded_ownership(account, order).is_some() {
                continue;
            }
            // one the engine has cancelled is not adopted: it would stand for the stop that replaces it
            if replaces && !is_working_leg(order) {
                continue;
            }
            let slot = if entry_slot {
                is_full_slot_stop(order, exchange_name)
            } else {
                is_position_partial_stop(order)
            };
            if !slot {
                continue;
            }
            let own = if replaces {
                self.is_stop_of_sent_entry(order, account, orders, now)
            } else {
                self.is_own_leg_after_fill(order, account, now)
            };
            if own {
                self.remember_own_auto_stop(&order.id.clone(), account, now);
            }
        }
    }

    /// TS: keepOwnSlotTriggerRecorded. Where a take profit rebuilds the side's stop under a new
    /// id, only its trigger still names it: an open side's own stop keeps its current trigger
    /// recorded, and only that one. At a price it left, or once a stop settled as the trader's
    /// holds the slot, any stop found there is the trader's. TS default: `now` `Date.now()`.
    #[allow(clippy::too_many_arguments)] // the TS signature
    // ports JS `!(a <= b)`, which NaN satisfies
    #[allow(clippy::neg_cmp_op_on_partial_ord)]
    pub fn keep_own_slot_trigger_recorded(
        &mut self,
        account: &str,
        exchange_name: &str,
        orders: &[Rc<Order>],
        symbol: &str,
        side: PositionSide,
        own: Option<&Order>,
        now: f64,
    ) {
        if !rebuilds_slot_stop(exchange_name) {
            return;
        }
        let Some(own) = own else {
            let theirs =
                self.trader_full_slot_stop(account, orders, symbol, side, exchange_name, now);
            if let Some(theirs) = theirs
                && self
                    .auto_stop_ownership_pending(&theirs, account, exchange_name, now)
                    .is_none()
            {
                self.forget_own_auto_stop_legs(account, exchange_name, symbol, side, now);
            }
            return;
        };
        let Some(trigger) = stop_trigger_of(own) else {
            return;
        };
        if !is_full_slot_stop(own, exchange_name) {
            return;
        }
        let prefix = format!("{symbol}|{}|", side_name(side));
        let flat = format!("{prefix}{LEGS_FLAT}");
        let full_kind = full_leg_kind(exchange_name);
        let current = format!("{prefix}{full_kind}{}", js_number_string(trigger));
        let legs = self.legs_of(account);
        let flat_at = legs.get(&flat).copied().unwrap_or(f64::NEG_INFINITY);
        let at = legs.get(&current).copied().unwrap_or(f64::NEG_INFINITY);
        let price_of = |leg: &str| leg[prefix.len()..].to_owned();
        let at_trigger = |leg: &str| same_price_loose(js_number(&price_of(leg)), trigger);
        let prices: Vec<(&String, f64)> = legs
            .iter()
            .filter(|(leg, _)| {
                leg.starts_with(&prefix) && **leg != flat && !is_leg_marker(leg, &prefix)
            })
            .map(|(leg, time)| (leg, *time))
            .collect();
        // on a paired venue a newer sent price first reaches its slot before the one held is retired
        if !full_kind.is_empty()
            && at > flat_at
            && prices.iter().any(|(leg, time)| {
                leg[prefix.len()..].starts_with(full_kind)
                    && *time > at
                    && now - time < OWNERSHIP_GIVE_UP_MS
            })
        {
            return;
        }
        // a price an entry was sent with whose stop has not shown yet: kept from its send for
        // OWNERSHIP_GIVE_UP_MS, never renewed, and dropped once the own stop was seen there and moved off it
        let unshown: Vec<(&String, f64)> = prices
            .iter()
            .filter(|(leg, time)| !at_trigger(leg) && !(*time <= flat_at))
            .filter_map(|(leg, _)| {
                unshown_since(&legs, &prefix, &price_of(leg)).map(|since| (*leg, since))
            })
            .collect();
        let pending: Vec<&String> = unshown
            .iter()
            .filter(|(_, since)| within_send_wait(*since, now))
            .map(|(leg, _)| *leg)
            .collect();
        let expired: Vec<&String> = unshown
            .iter()
            .filter(|(_, since)| !within_send_wait(*since, now))
            .map(|(leg, _)| *leg)
            .collect();
        let sent_prefix = format!("{prefix}{LEGS_SENT}|");
        let shown: BTreeMap<String, f64> = legs
            .keys()
            .filter_map(|leg| {
                let price = leg.strip_prefix(&sent_prefix)?;
                if !same_price_loose(js_number(price), trigger) {
                    return None;
                }
                let since = unshown_since(&legs, &prefix, price)?;
                Some((
                    format!("{prefix}{LEGS_SHOWN}|{price}"),
                    math_max(now, since),
                ))
            })
            .collect();
        // a price older than the current one, or tied with it by an earlier write, was left: only a pending send is kept
        let left = prices.iter().any(|(leg, time)| {
            **leg != current && *time > flat_at && *time <= at && !pending.contains(leg)
        });
        if at > flat_at && !left && expired.is_empty() && now - at < OWN_LEG_MEMORY_MS / 2.0 {
            if !shown.is_empty() {
                self.write_legs(account, shown);
            }
            return;
        }
        // past another device's flat mark on a clock that runs ahead, or this would write on every pass until
        // then, and past an expired price stamped by such a clock, which this flat mark has to forget
        let from = expired
            .iter()
            .map(|leg| legs.get(*leg).copied().unwrap_or(f64::NEG_INFINITY) + 2.0)
            .fold(math_max(now, flat_at + 2.0), math_max);
        let mut written = BTreeMap::from([(flat, from - 1.0), (current, from)]);
        written.extend(shown);
        written.extend(pending.into_iter().map(|leg| (leg.clone(), from)));
        self.write_legs(account, written);
    }

    fn write_legs(&mut self, account: &str, legs: BTreeMap<String, f64>) {
        self.write_owned(AutoStopOwned {
            legs: Some(OwnedTimes::from([(account.to_owned(), legs)])),
            ..AutoStopOwned::default()
        });
    }

    /// TS: noteTraderFullStop. Every id in the side's Full slot is the trader's from here on;
    /// returns those that were auto stop loss's, for the caller to hand back if the send is refused.
    pub fn note_trader_full_stop(
        &mut self,
        account: &str,
        orders: &[Rc<Order>],
        symbol: &str,
        side: PositionSide,
        exchange_name: &str,
        now: f64,
    ) -> Vec<String> {
        let slot: Vec<&Rc<Order>> = orders
            .iter()
            .filter(|o| {
                o.status == OrderStatus::Open
                    && is_loss_stop_for(o, symbol, side)
                    && is_full_slot_stop(o, exchange_name)
            })
            .collect();
        self.forget_slot_stop(account, symbol, side);
        let own_before: Vec<String> = slot
            .iter()
            .filter(|o| self.owns_auto_stop(o, orders, account, now))
            .map(|o| o.id.clone())
            .collect();
        let ids: Vec<String> = slot.iter().map(|o| o.id.clone()).collect();
        self.disown_auto_stops(&ids, account, now);
        // Rust only: a rebuilt account's resident must not take them on again (TEAL-1060)
        for id in &ids {
            self.scoped.remove(&scope_key(account, id, symbol, side));
        }
        // a take profit rebuilds their stop under a new id: no trigger auto stop loss recorded may name it then
        if rebuilds_slot_stop(exchange_name) {
            self.forget_own_auto_stop_legs(account, exchange_name, symbol, side, now);
        }
        own_before
    }

    /// TS: ownStopBesideNewTakeProfit. Auto stop loss's whole stop as a whole take profit about to be
    /// sent would find it: WOO's and BloFin's engine cancels it and places both as a pair, the stop
    /// under a new id (TEAL-939). `None` where the side's whole stop is the trader's, or not the only one.
    #[allow(clippy::too_many_arguments)] // the TS signature
    pub fn own_stop_beside_new_take_profit(
        &self,
        account: &str,
        exchange_name: &str,
        orders: &[Rc<Order>],
        symbol: &str,
        side: PositionSide,
        (amount, close): (f64, bool),
        now: f64,
    ) -> Option<Rc<Order>> {
        if !pairs_by_replacement(exchange_name) || (amount != 0.0 && !close) {
            return None;
        }
        let mut whole = orders.iter().filter(|o| {
            is_working_leg(o)
                && is_loss_stop_for(o, symbol, side)
                && is_full_slot_stop(o, exchange_name)
        });
        let (stop, None) = (whole.next()?, whole.next()) else {
            return None;
        };
        self.owns_auto_stop(stop, orders, account, now)
            .then(|| Rc::clone(stop))
    }

    /// TS: noteOwnStopPlacedAgain. The take profit landed and its answer names the new pair's orders:
    /// the stop among them is `own` put back, unless the trader took the slot meanwhile. Proof is the
    /// answered id and the price together, never the price alone (TEAL-645).
    pub fn note_own_stop_placed_again(
        &mut self,
        account: &str,
        exchange_name: &str,
        own: &Rc<Order>,
        answered: &[String],
        now: f64,
    ) {
        let Some(price) = stop_trigger_of(own) else {
            return;
        };
        if !self.owns_auto_stop(own, std::slice::from_ref(own), account, now) {
            return;
        }
        for id in answered {
            self.placed_again.insert(
                (account.to_owned(), stop_row_id(exchange_name, id)),
                PlacedAgain {
                    symbol: own.symbol.clone(),
                    side: stop_guards_side(own),
                    price,
                    at: now,
                },
            );
        }
    }

    /// TS: adoptOwnStopsPlacedAgain. Records such a stop as ours when its row first shows. One at
    /// another price, or first seen after the wait, is the trader's, as is one the record names so.
    pub fn adopt_own_stops_placed_again(
        &mut self,
        account: &str,
        exchange_name: &str,
        orders: &[Rc<Order>],
        now: f64,
    ) {
        self.placed_again
            .retain(|_, again| now - again.at < OWNERSHIP_GIVE_UP_MS);
        if self.placed_again.is_empty() {
            return;
        }
        for order in orders {
            let key = (account.to_owned(), order.id.clone());
            let shown = self.placed_again.get(&key).is_some_and(|again| {
                is_working_leg(order) && is_loss_stop_for(order, &again.symbol, again.side)
            });
            if !shown {
                continue;
            }
            let Some(again) = self.placed_again.remove(&key) else {
                continue;
            };
            if stop_trigger_of(order).is_some_and(|at| same_price_loose(at, again.price))
                && is_full_slot_stop(order, exchange_name)
                && self.recorded_ownership(account, order).is_none()
            {
                self.remember_own_auto_stop_on(&order.id, account, &order.symbol, again.side, now);
            }
        }
    }

    /// TS: ownBracketRestsUnderFullSlot.
    pub fn own_bracket_rests_under_full_slot(
        &self,
        account: &str,
        orders: &[Rc<Order>],
        symbol: &str,
        side: PositionSide,
        exchange_name: &str,
        now: f64,
    ) -> bool {
        if exchange_name != "hyrotrader" || !keeps_full_stop_on(exchange_name) {
            return false;
        }
        let opening = match side {
            PositionSide::Long => OrderSide::Buy,
            PositionSide::Short => OrderSide::Sell,
        };
        orders.iter().any(|entry| {
            if entry.symbol != symbol || !is_working_opening_row(entry, opening, orders, None) {
                return false;
            }
            let legs: Vec<&Rc<Order>> = orders
                .iter()
                .filter(|o| {
                    o.parent_id.as_deref() == Some(entry.id.as_str())
                        && o.id != entry.id
                        && is_loss_stop_for(o, symbol, side)
                        && is_working_leg(o)
                })
                .collect();
            let bracketed = entry.stop_loss.is_some_and(|stop| stop > 0.0) || !legs.is_empty();
            bracketed
                && (self.is_own_entry(entry, account)
                    || legs
                        .iter()
                        .any(|leg| self.owns_auto_stop(leg, orders, account, now)))
        })
    }

    /// TS: markAutoStopOwnershipFresh.
    pub fn mark_auto_stop_ownership_fresh(&mut self) {
        if !self.owned.fresh {
            self.write_owned(AutoStopOwned {
                fresh: true,
                ..AutoStopOwned::default()
            });
        }
    }

    /// TS: adoptLegacyAutoStops. TS's `Date.now()` is `now`.
    pub fn adopt_legacy_auto_stops(
        &mut self,
        account: &str,
        exchange_name: &str,
        orders: &[Rc<Order>],
        orders_loaded: bool,
        now: f64,
    ) {
        let record = &self.owned;
        if self.resident
            || record.fresh
            || record
                .adopted
                .as_ref()
                .is_some_and(|adopted| adopted.get(account) == Some(&true))
            || !orders_loaded
        {
            return;
        }
        let at = now;
        let adopt_from = record.adopt_from.unwrap_or(at);
        let mut adopted: Vec<String> = Vec::new();
        let mut adopt = |id: &str| {
            if !adopted.iter().any(|held| held == id) {
                adopted.push(id.to_owned());
            }
        };
        if at - adopt_from <= LEGACY_ADOPTION_WINDOW_MS {
            let standalone: Vec<&Rc<Order>> = orders
                .iter()
                .filter(|o| {
                    o.status == OrderStatus::Open
                        && !o.is_attached()
                        && !is_auto_stop_client_order_id(o.client_order_id.as_deref())
                        && self.recorded_ownership(account, o).is_none()
                        && is_loss_stop_for(o, &o.symbol, stop_guards_side(o))
                })
                .collect();
            if SLOT_VENUES.contains(&exchange_name) {
                for full in standalone.iter().filter(|o| is_position_full_stop(o)) {
                    let Some(price) = stop_trigger_of(full) else {
                        continue;
                    };
                    for o in &standalone {
                        let same_side = o.symbol == full.symbol
                            && stop_guards_side(o) == stop_guards_side(full);
                        if same_side
                            && stop_trigger_of(o).is_some_and(|t| same_price_loose(t, price))
                        {
                            adopt(&o.id);
                        }
                    }
                }
            } else if !NO_LEGACY_ADOPTION_VENUES.contains(&exchange_name) {
                // OKX lists the trader's sized trailing stops at size 0 too (TEAL-939)
                let whole = |o: &Order| {
                    if TRADER_WHOLE_STOP_VENUES.contains(&exchange_name) {
                        is_full_slot_stop(o, exchange_name)
                    } else {
                        is_full_stop(o)
                    }
                };
                for o in standalone.iter().filter(|o| whole(o)) {
                    adopt(&o.id);
                }
            }
        }
        let mut ids = OwnedTimes::new();
        ids.insert(
            account.to_owned(),
            adopted.into_iter().map(|id| (id, at)).collect(),
        );
        self.write_owned(AutoStopOwned {
            ids: Some(ids),
            adopted: Some(BTreeMap::from([(account.to_owned(), true)])),
            adopt_from: Some(adopt_from),
            ..AutoStopOwned::default()
        });
    }

    /// TS: traderHoldsFullSlot.
    pub fn trader_holds_full_slot(
        &self,
        account: &str,
        orders: &[Rc<Order>],
        symbol: &str,
        side: PositionSide,
        exchange_name: &str,
        now: f64,
    ) -> bool {
        self.trader_full_slot_stop(account, orders, symbol, side, exchange_name, now)
            .is_some()
    }

    /// TS: traderFullSlotStop.
    pub fn trader_full_slot_stop(
        &self,
        account: &str,
        orders: &[Rc<Order>],
        symbol: &str,
        side: PositionSide,
        exchange_name: &str,
        now: f64,
    ) -> Option<Rc<Order>> {
        orders
            .iter()
            .find(|o| {
                o.status == OrderStatus::Open
                    && is_loss_stop_for(o, symbol, side)
                    && !o.is_attached()
                    && is_full_slot_stop(o, exchange_name)
                    && !self.owns_auto_stop(o, orders, account, now)
            })
            .cloned()
    }

    /// TS: ownsAutoStop. The record's later word, then the tag, then an own entry's attached leg,
    /// then that leg after its fill. TS default: `Date.now()` (inside `isOwnLegAfterFill`) is `now`.
    pub fn owns_auto_stop(
        &self,
        order: &Order,
        orders: &[Rc<Order>],
        account: &str,
        now: f64,
    ) -> bool {
        if let Some(recorded) = self.recorded_ownership(account, order) {
            return recorded;
        }
        if is_auto_stop_client_order_id(order.client_order_id.as_deref()) {
            return true;
        }
        if order.is_attached()
            && let Some(parent_id) = &order.parent_id
            && *parent_id != order.id
        {
            return orders
                .iter()
                .find(|o| o.id == *parent_id)
                .is_some_and(|entry| self.is_own_entry(entry, account));
        }
        // Orderly lists an entry's stop under a group the entry's send answered with, never under the entry
        if let Some(parent_id) = &order.parent_id
            && recorded_at(&self.owned, OwnedMap::Entries, account, parent_id).is_some()
        {
            return true;
        }
        self.is_own_leg_after_fill(order, account, now)
    }

    /// TS: setAutoStopOwnedReader. `has_reader` is whether the host registered one.
    pub fn set_auto_stop_owned_reader(&mut self, has_reader: bool) {
        self.has_reader = has_reader;
        self.forget_ownership_reads();
    }

    fn forget_ownership_reads(&mut self) {
        self.first_seen.clear();
        self.moved_by_other.clear();
        self.folded_read_started_at = f64::NEG_INFINITY;
        self.read_attempt_at = f64::NEG_INFINITY;
        self.read_in_flight = false;
        self.read_generation += 1;
        self.reads.clear();
    }

    /// TS: readServerRecord. Queues a read when one is due.
    fn read_server_record(&mut self, now: f64, interval: f64) {
        if !self.has_reader || self.read_in_flight || now - self.read_attempt_at < interval {
            return;
        }
        self.read_in_flight = true;
        self.read_attempt_at = now;
        self.reads.push(OwnershipRead {
            generation: self.read_generation,
            started_at: now,
        });
    }

    /// The answer to a queued read: the stored record, or `None` when it failed.
    pub fn fold_server_record(&mut self, read: OwnershipRead, stored: Option<&Value>) {
        if read.generation != self.read_generation {
            return;
        }
        if let Some(stored) = stored {
            self.merge_read_record(stored);
            self.folded_read_started_at = math_max(self.folded_read_started_at, read.started_at);
        }
        self.read_in_flight = false;
    }

    /// A record the server read returned, merged into page memory (TS readServerRecord's fold).
    pub fn merge_read_record(&mut self, stored: &Value) {
        self.page =
            merge_auto_stop_owned(&self.page, &read_auto_stop_owned(stored)).unwrap_or_default();
        self.owned = merge_auto_stop_owned(&self.stored, &self.page).unwrap_or_default();
    }

    /// The page's one reader as a host runs it for every engine (TS readServerRecord's module
    /// state): when its latest successful read began, its last attempt, and whether one is out.
    pub fn set_page_reader(&mut self, folded_started_at: f64, attempt_at: f64, in_flight: bool) {
        self.folded_read_started_at = folded_started_at;
        self.read_attempt_at = attempt_at;
        self.read_in_flight = in_flight;
    }

    // ports JS `!(a > b)`, which NaN satisfies
    #[allow(clippy::neg_cmp_op_on_partial_ord)]
    fn note_seen(seen: &mut BTreeMap<String, f64>, key: String, now: f64) {
        if seen.len() >= SEEN_MAP_CAP {
            seen.retain(|_, at| !(now - *at >= OWNERSHIP_GIVE_UP_MS));
        }
        seen.insert(key, now);
    }

    /// TS: autoStopOwnershipPending. `None` once this stop's owner is known, else the ms until it
    /// is worth looking again; queues a read when one is due.
    pub fn auto_stop_ownership_pending(
        &mut self,
        order: &Order,
        account: &str,
        exchange_name: &str,
        now: f64,
    ) -> Option<f64> {
        if order.status != OrderStatus::Open || !may_be_unrecorded_auto_stop(order, exchange_name) {
            return None;
        }
        if self.recorded_ownership(account, order).is_some() {
            return None;
        }
        let seen_key = format!("{account}|{}", order.id);
        let seen = match self.first_seen.get(&seen_key) {
            Some(seen) => *seen,
            None => {
                Self::note_seen(&mut self.first_seen, seen_key, now);
                now
            }
        };
        if now - seen >= OWNERSHIP_GIVE_UP_MS {
            if now - seen < OWNERSHIP_GIVE_UP_MS + LATE_READ_FOR_MS {
                self.read_server_record(now, LATE_READ_INTERVAL_MS);
            }
            return None;
        }
        // a stop last changed long before this page saw it was recorded long ago
        let changed = if order.last_update.is_finite() && order.last_update > 1e12 {
            order.last_update
        } else {
            seen
        };
        let due = math_min(seen, changed) + OWNERSHIP_SETTLE_MS;
        if self.has_reader && self.folded_read_started_at >= due {
            return None;
        }
        if now >= due {
            self.read_server_record(now, READ_INTERVAL_MS);
        }
        Some(math_max(
            500.0,
            math_min(due - now, seen + OWNERSHIP_GIVE_UP_MS - now),
        ))
    }

    /// TS: autoStopLateOwnershipRead.
    pub fn auto_stop_late_ownership_read(
        &mut self,
        order: &Order,
        account: &str,
        exchange_name: &str,
        now: f64,
    ) -> Option<f64> {
        if order.status != OrderStatus::Open || !may_be_unrecorded_auto_stop(order, exchange_name) {
            return None;
        }
        let seen = *self.first_seen.get(&format!("{account}|{}", order.id))?;
        if self.recorded_ownership(account, order).is_some() {
            return None;
        }
        if now - seen < OWNERSHIP_GIVE_UP_MS
            || now - seen >= OWNERSHIP_GIVE_UP_MS + LATE_READ_FOR_MS
        {
            return None;
        }
        self.read_server_record(now, LATE_READ_INTERVAL_MS);
        Some(LATE_READ_INTERVAL_MS)
    }

    /// TS: noteAutoStopMovedByOther.
    pub fn note_auto_stop_moved_by_other(
        &mut self,
        order: &Order,
        account: &str,
        exchange_name: &str,
        now: f64,
    ) {
        if order.is_attached() || is_auto_stop_client_order_id(order.client_order_id.as_deref()) {
            return;
        }
        if !may_be_unrecorded_auto_stop(order, exchange_name) {
            return;
        }
        Self::note_seen(
            &mut self.moved_by_other,
            format!("{account}|{}", order.id),
            now,
        );
    }

    /// Whether another session was seen moving the stop, and no read has settled whose it is.
    pub(super) fn moved_by_another(&self, order: &Order, account: &str) -> bool {
        let id = format!("{account}|{}", order.id);
        self.moved_by_other.contains_key(&id)
    }

    /// TS: autoStopMoveRecheck.
    pub fn auto_stop_move_recheck(
        &mut self,
        order: &Order,
        account: &str,
        now: f64,
    ) -> Option<f64> {
        let id = format!("{account}|{}", order.id);
        let moved_at = *self.moved_by_other.get(&id)?;
        let due = moved_at + RECHECK_SETTLE_MS;
        if (self.has_reader && self.folded_read_started_at >= due)
            || now - moved_at >= OWNERSHIP_GIVE_UP_MS
        {
            self.moved_by_other.remove(&id);
            return None;
        }
        if now >= due {
            self.read_server_record(now, RECHECK_READ_INTERVAL_MS);
        }
        Some(math_max(
            500.0,
            math_min(
                math_max(due - now, RECHECK_READ_INTERVAL_MS),
                moved_at + OWNERSHIP_GIVE_UP_MS - now,
            ),
        ))
    }

    /// Whether any own attached leg's trigger is remembered (the page memory a user change forgets).
    pub fn remembers_own_leg_triggers(&self) -> bool {
        !self.own_leg_triggers.is_empty()
    }

    /// TS: forgetOwnAutoStops. Page memory only: the synced record belongs to the settings.
    pub fn forget_own_auto_stops(&mut self) {
        self.page = AutoStopOwned::default();
        self.owned = self.stored.clone();
        self.own_leg_triggers.clear();
        self.beside_own_since.clear();
        self.placed_again.clear();
        self.forget_ownership_reads();
    }

    /// TS: isRestingEntryStop. A resting entry's own stop, `parent_id` or not (TEAL-1076): KuCoin's
    /// `<entry>__stop_loss` carries the entry's client id, Hyperliquid's sized stop the entry's tag.
    /// Hyperliquid names no entry, so any own sized stop counts while an own entry rests there.
    pub fn is_resting_entry_stop(
        &self,
        order: &Order,
        orders: &[Rc<Order>],
        account: &str,
    ) -> bool {
        if order.is_attached() {
            return true;
        }
        if !is_protective_stop(order) || !order.reduce_only || is_full_stop(order) {
            return false;
        }
        let opens = |o: &Order| {
            o.symbol == order.symbol
                && o.side != order.side
                && !o.reduce_only
                && o.close != Some(true)
                // one whose cancel is unanswered may still fill, and then needs its stop
                && (is_working_leg(o) || o.status == OrderStatus::Canceling)
        };
        if let Some((entry_id, _)) = order.id.split_once("__")
            && orders.iter().any(|o| o.id == entry_id && opens(o))
        {
            return true;
        }
        order
            .client_order_id
            .as_deref()
            .is_some_and(|id| id.starts_with(AUTO_STOP_CLOID_PREFIX))
            && orders
                .iter()
                .any(|o| opens(o) && self.is_own_entry(o, account))
    }

    /// TS: wholeStopOf. The side's one auto stop among `orders`: Full position slot first, then any
    /// whole stop, then the lowest venue id. `listed` is every order the store shows, where an entry
    /// is looked up whatever its status.
    pub fn whole_stop_of(
        &self,
        account: &str,
        orders: &[Rc<Order>],
        listed: &[Rc<Order>],
        symbol: &str,
        side: PositionSide,
        now: f64,
    ) -> Option<Rc<Order>> {
        let mut owned: Vec<&Rc<Order>> = orders
            .iter()
            .filter(|o| {
                is_loss_stop_for(o, symbol, side)
                    && !self.is_resting_entry_stop(o, listed, account)
                    && (is_full_stop(o) || o.reduce_only)
                    && self.owns_auto_stop(o, orders, account, now)
            })
            .collect();
        owned.sort_by(|a, b| by_venue_id(a, b));
        owned
            .iter()
            .find(|o| is_position_full_stop(o))
            .or_else(|| owned.iter().find(|o| is_full_stop(o)))
            .or_else(|| owned.first())
            .map(|o| Rc::clone(o))
    }

    /// TS: isTraderExitTrigger. The core's own "owned stop" shape (an exit-side trigger order
    /// that closes) that auto stop loss did not set (TEAL-689).
    pub fn is_trader_exit_trigger(
        &self,
        o: &Order,
        orders: &[Rc<Order>],
        account: &str,
        symbol: &str,
        side: PositionSide,
        now: f64,
    ) -> bool {
        let exit_side = match side {
            PositionSide::Long => OrderSide::Sell,
            PositionSide::Short => OrderSide::Buy,
        };
        o.symbol == symbol
            && o.side == exit_side
            && o.order_type != OrderType::Limit
            && o.order_type != OrderType::Market
            && (o.reduce_only || o.close == Some(true) || o.amount == 0.0)
            && !self.owns_auto_stop(o, orders, account, now)
    }

    /// TS: coreBookOf. The book without the trader's exit stops while the core cannot tell them
    /// apart; on a Full-stop venue the trader's Full slot stays in it.
    pub fn core_book_of(
        &self,
        book: &Book,
        account: &str,
        symbol: &str,
        side: PositionSide,
        exchange_name: Option<&str>,
        now: f64,
    ) -> Book {
        if CORE_CREDITS_TRADER_STOPS {
            return book.clone();
        }
        let orders = &book.orders;
        let slot = exchange_name
            .filter(|name| holds_one_whole_stop(name))
            .and_then(|name| self.trader_full_slot_stop(account, orders, symbol, side, name, now));
        let traders = |o: &Rc<Order>| {
            !slot.as_ref().is_some_and(|slot| Rc::ptr_eq(slot, o))
                && self.is_trader_exit_trigger(o, orders, account, symbol, side, now)
        };
        if !orders.iter().any(traders) {
            return book.clone();
        }
        let mut out = book.clone();
        out.orders = orders.iter().filter(|o| !traders(o)).cloned().collect();
        out
    }

    /// TS: autoStopOptionsOf. The core asks `ownsStop`/`ownsEntryBracket` only of the book's own
    /// rows; each is answered lazily for the order the core passes.
    pub fn auto_stop_options_of(
        &self,
        account: &str,
        orders: &[Rc<Order>],
        positions: &[HostPosition],
        symbol: &str,
        side: PositionSide,
        now: f64,
    ) -> AutoStopOptions {
        // TS: ownsStop asks of the stop the core passes, which may be a host row `orders` lacks
        let state = self.clone();
        let rows = orders.to_vec();
        let owner = account.to_owned();
        // TS: isTraderBracketedEntry, asked of the entry the core passes, its legs folded in: a
        // stop the venue keeps on a child row (Bybit) is the entry's too
        let recorded = self.owned.clone();
        let account_name = account.to_owned();
        let is_traders = move |o: &Order| {
            o.stop_loss.is_some_and(|stop| stop > 0.0)
                && !is_auto_stop_client_order_id(o.client_order_id.as_deref())
                && recorded_at(&recorded, OwnedMap::Entries, &account_name, &o.id).is_none()
        };
        AutoStopOptions {
            stop_order_id: self
                .whole_stop_of(account, orders, orders, symbol, side, now)
                .map(|o| o.id.clone()),
            liquidation_price: liquidation_price_of(positions, side),
            owns_stop: Some(HostFn(Rc::new(move |order: &Order| {
                state.owns_auto_stop(order, &rows, &owner, now)
            }))),
            owns_entry_bracket: Some(HostFn(Rc::new(
                move |entry: BracketEntry<'_>| match entry {
                    // a working entry carries no `stopLoss`, so it is never the trader's bracketed row
                    BracketEntry::Entry(_) => true,
                    BracketEntry::Order(order) => !is_traders(order),
                },
            ))),
            ..AutoStopOptions::default()
        }
    }

    /// TS: isAutoStopOrder. `account` is the order row's `account`; TS default: `orders` `[]`.
    pub fn is_auto_stop_order(
        &self,
        order: &Order,
        account: &str,
        market: Option<&Market>,
        exchange_name: Option<&str>,
        orders: &[Rc<Order>],
        now: f64,
    ) -> bool {
        let Some(exchange_name) = exchange_name else {
            return false;
        };
        let side = stop_guards_side(order);
        is_loss_stop_for(order, &order.symbol, side)
            && self.owns_auto_stop(order, orders, account, now)
            && self.auto_stop_active(account, market, exchange_name)
            && !self.is_auto_stop_excluded(account, &order.symbol, side)
    }

    // --- frozen max loss ---

    pub(super) fn frozen_side(
        &self,
        account: &str,
        symbol: &str,
        side: PositionSide,
    ) -> Option<&Value> {
        frozen_record(&self.frozen, account, symbol, side_name(side))
    }

    /// TS: isRestingRecord.
    pub(super) fn is_resting_record(
        &self,
        account: &str,
        symbol: &str,
        side: PositionSide,
    ) -> bool {
        self.frozen_side(account, symbol, side)
            .is_some_and(is_resting)
    }

    fn patch_frozen(
        &mut self,
        account: &str,
        symbol: &str,
        side: PositionSide,
        value: Option<Value>,
    ) {
        let name = side_name(side);
        // an open trade's record goes, or gives way to an entry's, only once that trade is over
        let ends = value.as_ref().is_none_or(is_resting)
            && self
                .frozen_side(account, symbol, side)
                .is_some_and(|record| !is_resting(record));
        if ends
            && self.settings_lag
            && frozen_record(&self.delivered_frozen, account, symbol, name)
                .is_some_and(|record| !is_resting(record))
        {
            self.ended_trades
                .insert((account.to_owned(), symbol.to_owned(), name));
        }
        self.write_frozen(account, symbol, name, value);
    }

    pub(super) fn write_frozen(
        &mut self,
        account: &str,
        symbol: &str,
        side: &str,
        value: Option<Value>,
    ) {
        let mut all = self.frozen.as_object().cloned().unwrap_or_default();
        let mut account_row = object(all.get(account)).cloned().unwrap_or_default();
        let mut symbol_row = object(account_row.get(symbol)).cloned().unwrap_or_default();
        symbol_row.remove(side);
        if let Some(value) = value {
            symbol_row.insert(side.to_owned(), value);
        }
        account_row.remove(symbol);
        if !symbol_row.is_empty() {
            account_row.insert(symbol.to_owned(), Value::Object(symbol_row));
        }
        all.remove(account);
        if !account_row.is_empty() {
            all.insert(account.to_owned(), Value::Object(account_row));
        }
        self.frozen = Value::Object(all);
    }

    /// TS: openFrozenMaxLosses. The account's open trades' records (never a resting one), each with the text
    /// that tells it from a later trade's.
    pub(super) fn open_frozen_max_losses(
        &self,
        account: &str,
    ) -> Vec<(String, PositionSide, String)> {
        let Some(row) = object(object(Some(&self.frozen)).and_then(|all| all.get(account))) else {
            return Vec::new();
        };
        row.keys()
            .flat_map(|symbol| {
                [PositionSide::Long, PositionSide::Short].map(|side| {
                    let record = self.frozen_side(account, symbol, side)?;
                    (!is_resting(record)).then(|| (symbol.clone(), side, record.to_string()))
                })
            })
            .flatten()
            .collect()
    }

    /// TS: forgetOpenFrozenMaxLoss. That trade is over (TEAL-1071).
    pub(super) fn forget_open_frozen_max_loss(
        &mut self,
        account: &str,
        symbol: &str,
        side: PositionSide,
    ) {
        if !self.is_resting_record(account, symbol, side) {
            self.patch_frozen(account, symbol, side, None);
        }
    }

    /// TS: withoutUnshownTrades (TEAL-1071). On a loaded list that shows no position on a side, an open trade's
    /// record prices nothing: it is a closed trade's, or that of a trade the list still lacks, which its row
    /// brings back.
    pub(super) fn without_unshown_trades(
        &self,
        frozen: PerSide,
        book: &Book,
        account: &str,
        symbol: &str,
    ) -> PerSide {
        if !book.positions_loaded {
            return frozen;
        }
        let counts = |side: PositionSide| {
            self.is_resting_record(account, symbol, side)
                || book.positions.iter().any(|p| {
                    p.symbol == symbol
                        && p.side == side
                        && (p.contracts != 0.0 || p.notional != Some(0.0))
                })
        };
        PerSide {
            long: frozen.long.filter(|_| counts(PositionSide::Long)),
            short: frozen.short.filter(|_| counts(PositionSide::Short)),
        }
    }

    /// TS: learnedAutoStopBand.
    pub fn learned_auto_stop_band(
        &self,
        account: &str,
        symbol: &str,
        side: PositionSide,
    ) -> Option<f64> {
        self.learned_bands
            .get(&band_key(account, symbol, side))
            .copied()
    }

    /// TS: learnAutoStopBand.
    pub fn learn_auto_stop_band(
        &mut self,
        account: &str,
        symbol: &str,
        side: PositionSide,
        bps: f64,
    ) {
        self.learned_bands
            .insert(band_key(account, symbol, side), bps);
    }

    /// TS: forgetLearnedAutoStopBand.
    pub fn forget_learned_auto_stop_band(
        &mut self,
        account: &str,
        symbol: &str,
        side: PositionSide,
    ) {
        self.learned_bands.remove(&band_key(account, symbol, side));
    }

    /// TS: forgetLearnedAutoStopBandsBeyond. The bands of `account`'s symbols not in `live`.
    pub fn forget_learned_bands_beyond(&mut self, account: &str, kept: &dyn Fn(&str) -> bool) {
        self.learned_bands.retain(|key, _| {
            let mut parts = key.split('\u{0}');
            parts.next() != Some(account) || parts.next().is_none_or(kept)
        });
    }

    /// TS: withLearnedAutoStopBand. The book with each side's learned band, if any.
    pub(super) fn with_learned_auto_stop_band(
        &self,
        book: Book,
        account: &str,
        symbol: &str,
    ) -> Book {
        let long = self.learned_auto_stop_band(account, symbol, PositionSide::Long);
        let short = self.learned_auto_stop_band(account, symbol, PositionSide::Short);
        if long.is_none() && short.is_none() {
            return book;
        }
        Book {
            auto_stop_max_adverse_move_bps: Some(PerSide { long, short }),
            ..book
        }
    }

    /// TS: noteAutoStopTrade. Freeze the side's max loss when it opens or an entry rests, forget a resting
    /// record when flat. An open trade's record ends only in `closed_trade.rs` (TEAL-1071), so proven or not
    /// makes no difference here; TS still drops one on `flat`. TS default: `renew` false.
    /// `currency` is what `resolved` is in, saved beside it. A record in another currency, or in none, is kept:
    /// it says which trade is open, and its number applies again once the side is priced in that currency.
    #[allow(clippy::too_many_arguments)]
    pub fn note_auto_stop_trade(
        &mut self,
        account: &str,
        symbol: &str,
        side: PositionSide,
        state: Option<AutoStopTradeState>,
        current: &MaxLoss,
        resolved: Option<f64>,
        renew: bool,
        currency: &str,
    ) {
        let Some(state) = state else { return };
        let resting_record = self.is_resting_record(account, symbol, side);
        if matches!(
            state,
            AutoStopTradeState::Flat | AutoStopTradeState::IdleUnproven
        ) {
            if resting_record {
                self.patch_frozen(account, symbol, side, None);
            }
            return;
        }
        let resting = state != AutoStopTradeState::Open;
        let held = frozen_max_loss_for(Some(&self.frozen), account, symbol, side, current);
        if resting && held.is_some() && !resting_record {
            return;
        }
        if held.is_some() && resting_record == resting && !renew {
            return;
        }
        let Some(resolved) = resolved.filter(|value| is_positive_finite(*value)) else {
            // unreadable now: a resting record at the fill belongs to entries now filled
            if held.is_some() && resting_record != resting {
                self.patch_frozen(account, symbol, side, None);
            }
            return;
        };
        let mut record = Map::new();
        record.insert("value".into(), serde_json::json!(resolved));
        record.insert(
            "from".into(),
            serde_json::to_value(current).unwrap_or_default(),
        );
        if !currency.is_empty() {
            record.insert("currency".into(), Value::String(currency.to_owned()));
        }
        if resting {
            record.insert("resting".into(), Value::Bool(true));
        }
        self.patch_frozen(account, symbol, side, Some(Value::Object(record)));
    }

    /// TS: forgetFrozenMaxLossBeyond. Resting entries' records only: an open trade's ends in `closed_trade.rs`
    /// (TEAL-1071). `keeps` names a side whose record stays: an opening on its way.
    pub fn forget_frozen_max_loss_beyond(
        &mut self,
        account: &str,
        live: &BTreeSet<String>,
        keeps: &dyn Fn(&str, PositionSide) -> bool,
    ) {
        let Some(row) = object(object(Some(&self.frozen)).and_then(|all| all.get(account))) else {
            return;
        };
        let beyond: Vec<String> = row
            .keys()
            .filter(|symbol| !live.contains(*symbol))
            .cloned()
            .collect();
        for symbol in beyond {
            for side in [PositionSide::Long, PositionSide::Short] {
                if self.is_resting_record(account, &symbol, side) && !keeps(&symbol, side) {
                    self.patch_frozen(account, &symbol, side, None);
                }
            }
        }
    }

    /// TS: forgetFrozenMaxLoss.
    pub fn forget_frozen_max_loss(&mut self) {
        self.frozen = Value::Object(Map::new());
    }

    // --- excluded positions (TEAL-600) ---

    /// TS: isAutoStopExcluded.
    pub fn is_auto_stop_excluded(&self, account: &str, symbol: &str, side: PositionSide) -> bool {
        self.exclusion_mark(account, symbol, side) == Some(ExclusionMark::Excluded)
    }

    /// TS: isAutoStopExclusionPending. A page judges the side, and its verdict arrives in the settings;
    /// so does a resident (`SidePass::judge_pending`), whose verdict stays in memory.
    pub fn is_auto_stop_exclusion_pending(
        &self,
        account: &str,
        symbol: &str,
        side: PositionSide,
    ) -> bool {
        self.exclusion_mark(account, symbol, side) == Some(ExclusionMark::Pending)
    }

    /// TS: markOf.
    pub fn exclusion_mark(
        &self,
        account: &str,
        symbol: &str,
        side: PositionSide,
    ) -> Option<ExclusionMark> {
        self.excluded.get(account)?.get(symbol)?.get(side)
    }

    /// TS: autoStopExcludedSymbols. Sorted, where TS keeps insertion order.
    pub fn auto_stop_excluded_symbols(&self, account: &str) -> Vec<String> {
        self.excluded
            .get(account)
            .map(|row| row.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// TS: setAutoStopExclusions. Returns the sides not already excluded; one replaces a pending mark.
    pub fn set_auto_stop_exclusions(&mut self, exclusions: &[SideRef]) -> Vec<SideRef> {
        let mut next = if self.mode.auto_stop_loss {
            self.excluded.clone()
        } else {
            AutoStopExcluded::new()
        };
        let mut added = Vec::new();
        for exclusion in exclusions {
            let row = next.entry(exclusion.account.clone()).or_default();
            let sides = row.entry(exclusion.symbol.clone()).or_default();
            if sides.get(exclusion.side) == Some(ExclusionMark::Excluded) {
                continue;
            }
            sides.set(exclusion.side, Some(ExclusionMark::Excluded));
            added.push(exclusion.clone());
        }
        self.excluded = next;
        added
    }

    /// TS: forgetAutoStopExclusion, for either mark.
    pub fn forget_auto_stop_exclusion(&mut self, account: &str, symbol: &str, side: PositionSide) {
        self.settle_exclusion(account, symbol, side, None);
    }

    /// The verdict of [`Self::judges_pending`] on a pending side: past its max loss it is excluded,
    /// within it auto stop loss's.
    pub fn settle_pending_exclusion(
        &mut self,
        account: &str,
        symbol: &str,
        side: PositionSide,
        past: bool,
    ) {
        self.settle_exclusion(
            account,
            symbol,
            side,
            past.then_some(ExclusionMark::Excluded),
        );
    }

    /// Whether this state judges a pending side itself (TEAL-1043): a resident's does, as no page may
    /// be open to. A page judges and saves its own.
    pub fn judges_pending(&self) -> bool {
        self.resident
    }

    fn settle_exclusion(
        &mut self,
        account: &str,
        symbol: &str,
        side: PositionSide,
        held: Option<ExclusionMark>,
    ) {
        let Some(mark) = self.exclusion_mark(account, symbol, side) else {
            return;
        };
        if self.resident {
            let key = (account.to_owned(), symbol.to_owned(), side_name(side));
            // the settings' own mark stays the one compared against, however often it is settled
            self.settled
                .entry(key)
                .or_insert(SettledMark { stored: mark, held })
                .held = held;
        }
        self.put_exclusion_mark(account, symbol, side, held);
    }

    fn put_exclusion_mark(
        &mut self,
        account: &str,
        symbol: &str,
        side: PositionSide,
        mark: Option<ExclusionMark>,
    ) {
        let Some(row) = self.excluded.get_mut(account) else {
            return;
        };
        if let Some(sides) = row.get_mut(symbol) {
            sides.set(side, mark);
            if *sides == ExcludedSides::default() {
                row.remove(symbol);
            }
        }
        if row.is_empty() {
            self.excluded.remove(account);
        }
    }

    /// TS: forgetAutoStopExclusions.
    pub fn forget_auto_stop_exclusions(&mut self) {
        self.excluded.clear();
    }

    /// TS: showsAutoStopExcluded.
    pub fn shows_auto_stop_excluded(
        &self,
        account: &str,
        symbol: &str,
        side: PositionSide,
    ) -> bool {
        self.auto_stop_setting_on(account) && self.is_auto_stop_excluded(account, symbol, side)
    }

    /// TS: autoStopActiveForSide.
    pub fn auto_stop_active_for_side(
        &self,
        account: &str,
        market: Option<&Market>,
        exchange_name: &str,
        side: PositionSide,
    ) -> bool {
        self.auto_stop_active(account, market, exchange_name)
            && !market.is_some_and(|m| self.is_auto_stop_excluded(account, &m.symbol, side))
    }
}

/// TS: isLegMarker.
fn is_leg_marker(leg: &str, prefix: &str) -> bool {
    leg.strip_prefix(prefix).is_some_and(|rest| {
        rest.starts_with(&format!("{LEGS_SENT}|")) || rest.starts_with(&format!("{LEGS_SHOWN}|"))
    })
}

/// TS: unshownSince. When a sent entry's price went out, while the side's own stop has not been
/// seen there since.
fn unshown_since(legs: &BTreeMap<String, f64>, prefix: &str, price: &str) -> Option<f64> {
    let sent = *legs.get(&format!("{prefix}{LEGS_SENT}|{price}"))?;
    let shown = legs
        .get(&format!("{prefix}{LEGS_SHOWN}|{price}"))
        .copied()
        .unwrap_or(f64::NEG_INFINITY);
    (shown < sent).then_some(sent)
}

/// TS: withinSendWait. A send stamped further ahead than the wait came from a clock running ahead.
fn within_send_wait(since: f64, now: f64) -> bool {
    (now - since).abs() < OWNERSHIP_GIVE_UP_MS
}

/// JS `Number(text)` for a stored leg trigger.
fn js_number(text: &str) -> f64 {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0.0;
    }
    number_from_string(trimmed)
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
