//! The account-port entry points (TEAL-836, TEAL-657 row 3b): an opening's admission and a side's
//! Auto SL plan, decided on the account's [`AlgoStore`] through the adapter every store-only host
//! shares (`port::read_trade` and `cli_gate::read_store_book`, as the CLI gate and the resident read
//! it). A host passes only its synced policy record and the order; the wasm engine exports both.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use safe_cex_algos::AlgoStore;
use safe_cex_engine::model as engine;
use safe_cex_num::{math_max, math_min};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use super::maintainer::{
    AmountLimits, CorePricing, OrdersRead, StoreView, plan_side, waits_for_balance,
};
use super::messages::RuntimeMessage;
use super::opening::{
    AutoStopRefusalReason, OpeningDecision, OpeningOptions, auto_stop_worded,
    decide_enforced_risk_opening,
};
use super::saved_max_loss::SavedMaxLoss;
use super::state::{AutoStopState, HostPosition};
use crate::cli_gate::{build_cli_enforced_risk_book, reserve_store_book};
use crate::port::{StoreExtras, TradeRead, lacks_margin_row, order_of, position_of, read_trade};
use crate::reservations::{Reservations, no_reservations};
use crate::settings::{
    AccountPolicy, PlannedStops, resolve_enforced_risk_account, with_enforced_risk_defaults,
};
use crate::types::{
    AutoStopOpeningAt, AutoStopOrRefused, Book, Candidate, GateMode, Order, OrderSide, Outcome,
    PerSide, PositionSide, WorkingEntry,
};
use crate::venues::attaches_stop_on_resting;

/// The account's synced policy record: each member is the stored `trade.*` settings value.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PolicyRecord {
    /// `trade.enforcedRiskMode`.
    #[serde(default)]
    pub mode: Value,
    /// `trade.enforcedRiskPlannedStops`; `null` reads as none.
    #[serde(default, deserialize_with = "null_as_default")]
    pub planned_stops: PlannedStops,
    /// `trade.enforcedRiskAutoStopFrozen`.
    #[serde(default)]
    pub frozen: Value,
    /// `trade.enforcedRiskAutoStopExcluded`.
    #[serde(default)]
    pub excluded: Value,
    /// `trade.enforcedRiskAutoStopOwned`.
    #[serde(default)]
    pub owned: Value,
}

fn null_as_default<'de, D: Deserializer<'de>, T: Default + Deserialize<'de>>(
    deserializer: D,
) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// The host's safe-cex order rows. The engine reads `extra.stopScope` only from its own frames,
/// so it is restored here: a position stop with no position must not read as a standalone one.
fn host_rows<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<engine::Order>, D::Error> {
    let rows = Vec::<Value>::deserialize(deserializer)?;
    rows.into_iter()
        .map(|row| {
            let scope = match row.pointer("/extra/stopScope").and_then(Value::as_str) {
                Some("position") => Some(engine::StopScope::Position),
                Some("standalone") => Some(engine::StopScope::Standalone),
                _ => None,
            };
            let mut order: engine::Order =
                serde_json::from_value(row).map_err(serde::de::Error::custom)?;
            if let Some(scope) = scope {
                order.extra.get_or_insert_with(Default::default).stop_scope = Some(scope);
            }
            Ok(order)
        })
        .collect()
}

impl PolicyRecord {
    fn state(&self) -> AutoStopState {
        AutoStopState::new(
            with_enforced_risk_defaults(&self.mode),
            &self.owned,
            &self.frozen,
            &self.excluded,
        )
    }
}

/// The Auto SL memory a host keeps between calls (TS module memory: attached-leg triggers,
/// first sightings, ownership reads), beside the settings each request carries.
#[derive(Default)]
pub struct RiskSession {
    state: Option<AutoStopState>,
    /// The signed-in owner's lifetime the memory belongs to.
    owner_lifetime: Option<u64>,
}

/// The page's one reader of the server's ownership record, which the host runs for every engine
/// (TS readServerRecord): when its latest successful read began, when it last tried, whether a
/// read is out, and every successful read's record merged. Absent times are never.
/// `policy.owned` stays the settings' record, as the web's reader merges into page memory.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnershipReader {
    #[serde(default)]
    pub folded_started_at: Option<f64>,
    #[serde(default)]
    pub attempt_at: Option<f64>,
    #[serde(default)]
    pub in_flight: bool,
    #[serde(default)]
    pub record: Option<Value>,
}

impl RiskSession {
    /// Whether a call has reached the session, so it holds Auto SL's memory.
    pub fn is_started(&self) -> bool {
        self.state.is_some()
    }

    /// The session's state with `policy`'s settings, as a settings change reaches the web's, and
    /// the page's reader as the host runs it (TS setAutoStopOwnedReader's reader).
    fn state(
        &mut self,
        owner_lifetime: Option<u64>,
        policy: &PolicyRecord,
        reader: Option<&OwnershipReader>,
    ) -> &mut AutoStopState {
        // TS forgetAutoStopState: a new owner lifetime forgets the page's memory (account names
        // repeat across logins, and a sign-out and back is a new lifetime)
        if self.owner_lifetime != owner_lifetime {
            self.state = None;
        }
        self.owner_lifetime = owner_lifetime;
        let state = self.state.get_or_insert_with(|| {
            // the host saves a plan's records itself, so its next request may still carry the old
            let mut state = policy.state().keeps_ended_trades();
            state.set_auto_stop_owned_reader(true);
            state
        });
        state.mode = with_enforced_risk_defaults(&policy.mode);
        state.set_stored_owned(&policy.owned);
        state.set_frozen_max_loss(&policy.frozen);
        state.set_auto_stop_excluded(&policy.excluded);
        // the answer carries the whole record
        state.take_owned_changes();
        let never = f64::NEG_INFINITY;
        let reader = reader.cloned().unwrap_or_default();
        if let Some(record) = &reader.record {
            state.merge_read_record(record);
        }
        state.set_page_reader(
            reader.folded_started_at.unwrap_or(never),
            reader.attempt_at.unwrap_or(never),
            reader.in_flight,
        );
        // the host runs the read: the plan's answer says when one is due
        state.take_ownership_reads();
        state
    }
}

/// An opening order to admit on `account`'s `symbol`. `now` is epoch ms.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpeningRequest {
    pub account: String,
    pub symbol: String,
    pub policy: PolicyRecord,
    pub candidate: Candidate,
    pub gate_mode: GateMode,
    /// An order that only opens (a program's): no part of it is credited as closing (TS
    /// planOpening's `opening`).
    #[serde(default)]
    pub opening: bool,
    pub now: f64,
    /// The host's openings sent but not in the store yet, which the gate reserves like resting ones.
    #[serde(default)]
    pub extra_entries: Vec<WorkingEntry>,
    /// The host's record of each side's farthest entry bracket (`readFarthestBrackets`).
    #[serde(default)]
    pub farthest_brackets: PerSide,
    /// The host's terms for stops with an amend not yet settled (`resolveUncertainStops`).
    #[serde(default)]
    pub stop_terms: Vec<StopTerms>,
    /// The host's reservation ledger for the account, after `withAdoptedSendRows`.
    #[serde(default)]
    pub reservations: Option<Reservations>,
    /// The host's in-progress rows as TS mergeOrdersWithInProgress keeps them (its `creating`
    /// and `rest`): placements, cancels and amends the store may not show yet.
    #[serde(default, deserialize_with = "host_rows")]
    pub in_progress_orders: Vec<engine::Order>,
    /// The page's ownership reader as the host runs it; absent, it has never read.
    #[serde(default)]
    pub ownership_reader: Option<OwnershipReader>,
    /// The signed-in owner's lifetime (TS getAccountOwnerLifetime), which moves at every sign-in
    /// and sign-out: a change forgets the session's memory, as the web's does.
    #[serde(default)]
    pub owner_lifetime: Option<u64>,
}

/// What [`decide_opening`] answers, tagged by `kind`.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
#[allow(clippy::large_enum_variant)] // one answer per call
pub enum OpeningAnswer {
    /// The store lists no such market yet.
    NoMarket,
    /// Auto SL refused the order before the gate saw it.
    Refuse {
        reason: AutoStopRefusalReason,
        message: RuntimeMessage,
        /// The request's ledger with the resting orders reserved, for the host to keep.
        #[serde(skip_serializing_if = "Option::is_none")]
        reservations: Option<Reservations>,
    },
    /// The gate's outcome on the admitted candidate (its legs and attached stop as sent).
    Decision {
        outcome: Outcome,
        worded: Option<RuntimeMessage>,
        candidate: Candidate,
        auto_stop: Option<AutoStopOpeningAt>,
        auto_sized: bool,
        /// As on `Refuse`.
        #[serde(skip_serializing_if = "Option::is_none")]
        reservations: Option<Reservations>,
    },
}

/// One side's Auto SL as the maintainer would price it now.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoStopRequest {
    pub account: String,
    pub symbol: String,
    pub side: PositionSide,
    pub policy: PolicyRecord,
    pub now: f64,
    /// As [`OpeningRequest::extra_entries`]: the side is priced with them.
    #[serde(default)]
    pub extra_entries: Vec<WorkingEntry>,
    /// As [`OpeningRequest::farthest_brackets`].
    #[serde(default)]
    pub farthest_brackets: PerSide,
    /// As [`OpeningRequest::stop_terms`].
    #[serde(default)]
    pub stop_terms: Vec<StopTerms>,
    /// As [`OpeningRequest::reservations`], read only.
    #[serde(default)]
    pub reservations: Option<Reservations>,
    /// As [`OpeningRequest::in_progress_orders`].
    #[serde(default, deserialize_with = "host_rows")]
    pub in_progress_orders: Vec<engine::Order>,
    /// As [`OpeningRequest::ownership_reader`].
    #[serde(default)]
    pub ownership_reader: Option<OwnershipReader>,
    /// As [`OpeningRequest::owner_lifetime`].
    #[serde(default)]
    pub owner_lifetime: Option<u64>,
    /// [`StoreView::positions_requested_at`], [`StoreView::positions_undated`] and
    /// [`StoreView::private_live`], which the wasm store does not carry. Left out, only a position
    /// seen to leave the list ends its trade's frozen max loss.
    #[serde(default)]
    pub positions_requested_at: Option<f64>,
    #[serde(default)]
    pub positions_undated: u64,
    #[serde(default)]
    pub private_live: bool,
}

/// A stop row's terms while an amend of it may or may not have landed: the farthest trigger, the
/// smallest size and whole-position coverage only if every state it may be in covers the position.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StopTerms {
    pub id: String,
    pub symbol: String,
    pub price: f64,
    pub native_size: f64,
    pub whole: bool,
}

/// What [`plan_auto_stop`] answers, tagged by `kind`.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum AutoStopAnswer {
    /// The store lists no such market yet.
    NoMarket,
    /// The account is not enforced, the side is not judged yet, or the store cannot price it yet
    /// (its balance is unread).
    NotPlanned,
    Plan {
        result: AutoStopOrRefused,
        /// Whether the side holds a position; `None` while the list cannot say.
        open: Option<bool>,
        /// The list shows a position there, though an out-of-date one leaves `open` unknown.
        shown: bool,
        /// Place, tighten or grow a stop at `result`, never loosen one: the max loss may be another
        /// trade's or unreadable, or the positions are out of date (TEAL-1071, 1099, 1135).
        loosens_none: bool,
        /// The whole stop the maintainer would move.
        whole_stop_id: Option<String>,
        /// The frozen max loss record after this plan (`trade.enforcedRiskAutoStopFrozen`).
        frozen: Value,
        /// The ownership record after this plan (`trade.enforcedRiskAutoStopOwned`).
        owned: Value,
        /// Start the page reader's read now, begun at this request's `now`.
        ownership_read_due: bool,
    },
}

/// [`read_trade`], with a coin the venue lists no row for read as no balance, as the resident does.
fn trade_of(store: &AlgoStore, extras: &StoreExtras, symbol: &str) -> Option<TradeRead> {
    let mut trade = read_trade(store, extras, symbol)?;
    if lacks_margin_row(extras, &trade.market) {
        trade.adjusted_balance = f64::NAN;
    }
    Some(trade)
}

/// `symbol`'s position rows with their liquidation price, which the crate's `Position` does not
/// carry: TS reads the book's own rows (`book.positions`), so another symbol's liquidation never
/// bounds this one's stop.
fn host_positions(store: &AlgoStore, extras: &StoreExtras, symbol: &str) -> Vec<HostPosition> {
    store
        .positions
        .iter()
        .enumerate()
        .filter(|(_, p)| p.symbol == symbol)
        .map(|(i, p)| HostPosition {
            position: position_of(p, extras.contracts_native.get(i).copied().flatten()),
            liquidation_price: (p.liquidation_price.is_finite() && p.liquidation_price > 0.0)
                .then_some(p.liquidation_price),
        })
        .collect()
}

/// `store` as the host sees it (TS getOpenOrderWithInProgressForAccount): its in-progress rows
/// merged in, without stop rows still being created, and each stop row priced at the host's
/// terms, folded with the row so it is never nearer or larger than the venue shows it (TS
/// resolveUncertainStops, pricedRow).
fn with_host_rows<'a>(
    store: &'a AlgoStore,
    terms: &[StopTerms],
    in_progress: &[engine::Order],
) -> Cow<'a, AlgoStore> {
    let stop_like = |row: &engine::Order| {
        matches!(
            row.kind,
            engine::OrderType::StopLoss | engine::OrderType::TrailingStopLoss
        )
    };
    let creating =
        |row: &engine::Order| stop_like(row) && row.status == engine::OrderStatus::Creating;
    let mut ids = HashSet::new();
    let listed_once = store.orders.iter().all(|row| ids.insert(&row.id));
    if terms.is_empty()
        && in_progress.is_empty()
        && listed_once
        && !store
            .orders
            .iter()
            .any(|row| creating(row) || terminal(row))
    {
        return Cow::Borrowed(store);
    }
    let mut priced = store.clone();
    priced.orders = merged_with_in_progress(&store.orders, in_progress);
    // TS resolveUncertainStops: a complete list without the stop clears its amend record
    let orders_complete = store.loaded.as_ref().is_none_or(|loaded| loaded.orders);
    let native_of = |row: &engine::Order| {
        row.extra
            .as_ref()
            .and_then(|extra| extra.remaining_native)
            .unwrap_or(row.remaining)
    };
    let covers_whole = |row: &engine::Order| row.close == Some(true) || row.amount == 0.0;
    priced.orders.retain_mut(|row| {
        // a stop not yet at the venue protects nothing (TS resolveUncertainStops)
        if creating(row) {
            return false;
        }
        if !stop_like(row) {
            return true;
        }
        let venue = store
            .orders
            .iter()
            .find(|v| v.id == row.id && v.symbol == row.symbol);
        let protective = row.reduce_only || covers_whole(row);
        // a protective stop is priced from its amend record and the venue's own row, never the
        // host's row; with neither it protects nothing
        let (price, native, whole) = match (
            terms
                .iter()
                .find(|t| t.id == row.id && t.symbol == row.symbol)
                .filter(|_| venue.is_some() || !orders_complete),
            venue,
        ) {
            (None, _) if !protective => return true,
            (None, None) => return false,
            (None, Some(v)) => (v.price, native_of(v), covers_whole(v)),
            (Some(t), None) => (t.price, t.native_size, t.whole),
            (Some(t), Some(v)) => (
                match v.side {
                    engine::OrderSide::Sell => math_min(v.price, t.price),
                    engine::OrderSide::Buy => math_max(v.price, t.price),
                },
                math_min(t.native_size, native_of(v)),
                t.whole && covers_whole(v),
            ),
        };
        // TS pricedRow
        if price == row.price && native == native_of(row) && whole == covers_whole(row) {
            return true;
        }
        let extra = row.extra.get_or_insert_with(Default::default);
        extra.remaining_native = Some(native);
        row.price = price;
        if whole {
            row.amount = 0.0;
            return true;
        }
        // an unreadable (NaN) size is kept for the core to answer unknown, which fails closed
        if native <= 0.0 {
            return false;
        }
        if row.amount == 0.0 {
            row.amount = native;
        }
        row.close = Some(false);
        row.reduce_only = true;
        true
    });
    Cow::Owned(priced)
}

/// TS (web gate) takesReduceOnlyMarket: where the web sends a one-way flip's credited part
/// reduce-only. The market's own flag can only narrow it, never widen it, until TEAL-477
/// replaces the list on the web.
fn web_takes_reduce_only_market(venue: &str) -> bool {
    matches!(
        venue,
        "binance"
            | "binancepm"
            | "bybit"
            | "bybitdemo"
            | "bybitinverse"
            | "paper"
            | "okx"
            | "okxeu"
            | "bitget"
            | "hyperliquid"
    )
}

/// TS mergeOrdersWithInProgress on the rows the host kept (identity is the id, within one
/// account): placements first, then each venue row as the host's row with the venue's size and
/// fills, then the host's rows the venue does not list yet; a closed or cancelled row is dropped.
fn merged_with_in_progress(
    rows: &[engine::Order],
    in_progress: &[engine::Order],
) -> Vec<engine::Order> {
    let is_creating = |o: &&engine::Order| o.status == engine::OrderStatus::Creating;
    let rest: Vec<&engine::Order> = in_progress.iter().filter(|o| !is_creating(o)).collect();
    let venue_rows = rows
        .iter()
        .map(|row| match rest.iter().find(|o| o.id == row.id) {
            Some(host) if !terminal(row) => engine::Order {
                amount: row.amount,
                remaining: row.remaining,
                filled: row.filled,
                extra: row.extra.clone(),
                ..(*host).clone()
            },
            _ => row.clone(),
        });
    let mut seen = HashSet::new();
    in_progress
        .iter()
        .filter(is_creating)
        .cloned()
        .chain(venue_rows)
        .chain(rest.iter().map(|o| (*o).clone()))
        .filter(|o| seen.insert(o.id.clone()))
        .filter(|o| !terminal(o))
        .collect()
}

/// A closed or cancelled row, which the web's open-order list drops before folding legs.
fn terminal(row: &engine::Order) -> bool {
    matches!(
        row.status,
        engine::OrderStatus::Canceled | engine::OrderStatus::Closed
    )
}

/// TS withOrderStop: the side's planned stop becomes the farther of the plan and `own`.
fn with_order_stop(mut book: Book, side: PositionSide, own: Option<f64>) -> Book {
    let Some(own) = own else { return book };
    let planned = book.planned_stops.get_or_insert_with(PerSide::default);
    match side {
        PositionSide::Long => planned.long = Some(planned.long.map_or(own, |p| math_min(p, own))),
        PositionSide::Short => {
            planned.short = Some(planned.short.map_or(own, |p| math_max(p, own)))
        }
    }
    book
}

fn store_book(
    trade: &TradeRead,
    state: &AutoStopState,
    venue: &str,
    request: StoreBookRequest<'_>,
) -> (Book, Reservations) {
    let StoreBookRequest {
        account,
        policy,
        extra_entries,
        farthest_brackets,
        conditional,
        ledger,
        now,
    } = request;
    let policy_of_account = resolve_enforced_risk_account(&state.mode, account);
    // TS buildEnforcedRiskBook: the host's farthest-bracket record is read only under enforcement
    let farthest = match policy_of_account {
        AccountPolicy::Enforced(_) => farthest_brackets,
        _ => PerSide::default(),
    };
    let mut base = build_cli_enforced_risk_book(
        trade,
        account,
        policy_of_account,
        Some(&policy.planned_stops),
        PerSide::default(),
        extra_entries.iter().cloned().map(Rc::new).collect(),
    );
    // the record as the host holds it, never folded with the plan: without one, an unread
    // bracket is unknown (TS readFarthestBrackets drops a record a new row invalidates)
    base.farthest_brackets = farthest;
    base.attached_stop_on_resting = attaches_stop_on_resting(venue, conditional);
    base.reduce_only_market = base.reduce_only_market && web_takes_reduce_only_market(venue);
    let fresh = no_reservations();
    reserve_store_book(&base, ledger.unwrap_or(&fresh), account, now)
}

/// What [`store_book`] reads from a request.
struct StoreBookRequest<'a> {
    account: &'a str,
    policy: &'a PolicyRecord,
    extra_entries: &'a [WorkingEntry],
    farthest_brackets: PerSide,
    /// The order judged is a trigger, which no venue rests a stop on.
    conditional: bool,
    /// The host's ledger; without one, a fresh one.
    ledger: Option<&'a Reservations>,
    now: f64,
}

/// TS: decideEnforcedRiskOpening, on the account as its store shows it.
pub fn decide_opening(
    session: &mut RiskSession,
    store: &AlgoStore,
    extras: &StoreExtras,
    request: &OpeningRequest,
) -> OpeningAnswer {
    let store = &*with_host_rows(store, &request.stop_terms, &request.in_progress_orders);
    let state = session.state(
        request.owner_lifetime,
        &request.policy,
        request.ownership_reader.as_ref(),
    );
    let Some(trade) = trade_of(store, extras, &request.symbol) else {
        return OpeningAnswer::NoMarket;
    };
    let account = request.account.as_str();
    let exchange = store.venue.as_str();
    let candidate = &request.candidate;
    let side = match candidate.side {
        OrderSide::Buy => PositionSide::Long,
        OrderSide::Sell => PositionSide::Short,
    };
    // an excluded side is the trader's own
    let auto_stop_loss =
        state.auto_stop_active_for_side(account, Some(&trade.market), exchange, side);
    let (mut book, ledger) = store_book(
        &trade,
        state,
        exchange,
        StoreBookRequest {
            account,
            policy: &request.policy,
            extra_entries: &request.extra_entries,
            farthest_brackets: request.farthest_brackets,
            conditional: candidate.legs.iter().any(|leg| leg.trigger.is_some()),
            ledger: request.reservations.as_ref(),
            now: request.now,
        },
    );
    let reservations = request.reservations.is_some().then_some(ledger);
    // TS withAutoStopWording
    book.auto_stop_loss = auto_stop_loss;
    // without a reduce-only market the core credits no part of the order as closing
    if request.opening {
        book.reduce_only_market = false;
    }
    // TS planOpening: under Auto SL the add is held to the side's frozen max loss, and the
    // trader's own stop on the order takes the auto stop's place for it (TEAL-478)
    let own_stop_under_auto = auto_stop_loss && candidate.attached_stop.is_some();
    let mut candidate = candidate.clone();
    // the web never names a hedge leg: a placement cannot carry one, so it earns no closing credit
    candidate.position_side = None;
    let positions = host_positions(store, extras, &request.symbol);
    let book = if auto_stop_loss {
        let saved = SavedMaxLoss {
            pricing: &CorePricing,
            account,
            symbol: &request.symbol,
            positions: &positions,
            now: request.now,
        };
        state.with_frozen_max_loss(&book, saved, false)
    } else {
        // TS withOrderStop: outside Auto SL the order's own stop is the side's plan, so it rides a
        // resting order only where the venue rests one
        with_order_stop(book, side, candidate.attached_stop.take())
    };
    let options = OpeningOptions {
        account,
        exchange_name: Some(exchange),
    };
    match decide_enforced_risk_opening(
        state,
        &book,
        &candidate,
        request.gate_mode,
        auto_stop_loss && !own_stop_under_auto,
        options,
        &positions,
        request.now,
    ) {
        OpeningDecision::Refuse { reason, message } => OpeningAnswer::Refuse {
            reason,
            message,
            reservations,
        },
        OpeningDecision::Decision {
            outcome,
            worded,
            candidate,
            auto_stop,
            auto_sized,
        } => OpeningAnswer::Decision {
            // priced without the auto stop, its refusal is still auto stop loss's
            outcome: if own_stop_under_auto {
                auto_stop_worded(outcome)
            } else {
                outcome
            },
            worded,
            candidate,
            auto_stop,
            auto_sized,
            reservations,
        },
    }
}

/// TS: planSide for a held or resting side, on the account as its store shows it.
pub fn plan_auto_stop(
    session: &mut RiskSession,
    store: &AlgoStore,
    extras: &StoreExtras,
    request: &AutoStopRequest,
) -> AutoStopAnswer {
    // TS planSide decides the trade's state and its stops from the venue's own rows, and prices
    // on the host's book
    let venue_rows = store;
    let store = &*with_host_rows(store, &request.stop_terms, &request.in_progress_orders);
    let state = session.state(
        request.owner_lifetime,
        &request.policy,
        request.ownership_reader.as_ref(),
    );
    let Some(trade) = trade_of(store, extras, &request.symbol) else {
        return AutoStopAnswer::NoMarket;
    };
    let account = request.account.as_str();
    let exchange = store.venue.as_str();
    // the maintainer's own checks before it plans a side; an excluded side stays the trader's
    if !state.auto_stop_active_for_side(account, Some(&trade.market), exchange, request.side) {
        return AutoStopAnswer::NotPlanned;
    }
    let book = store_book(
        &trade,
        state,
        exchange,
        StoreBookRequest {
            account,
            policy: &request.policy,
            extra_entries: &request.extra_entries,
            farthest_brackets: request.farthest_brackets,
            conditional: false,
            ledger: request.reservations.as_ref(),
            now: request.now,
        },
    )
    .0;
    let orders: Vec<Rc<Order>> = venue_rows
        .orders
        .iter()
        .map(|o| Rc::new(order_of(o)))
        .collect();
    let positions = host_positions(store, extras, &request.symbol);
    let native: HashMap<&str, f64> = venue_rows
        .orders
        .iter()
        .filter_map(|o| Some((o.id.as_str(), o.extra.as_ref()?.remaining_native?)))
        .collect();
    let remaining_native = |order: &Order| native.get(order.id.as_str()).copied();
    let loaded = store.loaded.unwrap_or_default();
    let view = StoreView {
        exchange_name: exchange,
        orders: &orders,
        positions: &positions,
        positions_loaded: loaded.positions,
        balance_loaded: loaded.balance,
        positions_complete: loaded.positions_complete,
        positions_requested_at: request.positions_requested_at,
        positions_undated: request.positions_undated,
        private_live: request.private_live,
        orders_loaded: loaded.orders,
        orders_stale: loaded.orders_stale,
        positions_stale: loaded.positions_stale,
        account_orders_read_at: store.account_orders_read_at,
        market: Some(&trade.market),
        amount_limits: store.markets.get(&request.symbol).map_or_else(
            AmountLimits::default,
            |market| AmountLimits {
                min: market.limits.amount.min,
                max: market.limits.amount.max,
            },
        ),
        live_book: Some(&book),
        // waiting for a causal read and counting unproven fills are the maintainer's, around the plan
        orders_read: &|_| OrdersRead::Unprovable,
        remaining_native: &remaining_native,
        count_may_be_low: false,
    };
    // TEAL-1039: nothing is priced or frozen on a side not judged yet, or while its balance is unread
    if state.is_auto_stop_exclusion_pending(account, &request.symbol, request.side) {
        return AutoStopAnswer::NotPlanned;
    }
    if waits_for_balance(
        &CorePricing,
        state,
        account,
        &view,
        &request.symbol,
        request.side,
        request.now,
    ) {
        return AutoStopAnswer::NotPlanned;
    }
    let plan = plan_side(
        &CorePricing,
        state,
        account,
        &view,
        &request.symbol,
        request.side,
        None,
        request.now,
    );
    let Some(plan) = plan else {
        return AutoStopAnswer::NotPlanned;
    };
    let frozen = state.frozen().clone();
    let owned = state.owned().to_json();
    let ownership_read_due = !state.take_ownership_reads().is_empty();
    AutoStopAnswer::Plan {
        result: plan.result,
        open: plan.open,
        shown: plan.shown,
        loosens_none: plan.loosens_none
            || state.may_be_next_trade(account, &request.symbol, request.side),
        whole_stop_id: plan.whole.map(|o| o.id.clone()),
        frozen,
        owned,
        ownership_read_due,
    }
}

#[cfg(test)]
#[path = "account_tests.rs"]
mod tests;
