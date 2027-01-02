use crate::{Connection, Orderly, Pending, Seed, sign, symbol, wire::*};
use safe_cex_engine::ControlFrame;
use safe_cex_engine::Level;
use safe_cex_engine::coverage::{RowAdmission, SnapshotBuilder};
use safe_cex_engine::execution::{Cursor, PreparedObservation};
use safe_cex_engine::fence::StaleGuard;
use safe_cex_engine::json::ArrayAt;
use safe_cex_engine::log::code;
use safe_cex_engine::model::*;
use safe_cex_engine::request_context::RetryPolicy;
use safe_cex_engine::selected_read::{
    BackgroundReadError, ReadPolicy, ReadRequest, ReadRole, SelectedRead,
};
use safe_cex_engine::socket::Tick as SocketTick;
use safe_cex_engine::{Cx, Fill, Method, Response, SocketId, TimerId};
use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
#[cfg(not(target_arch = "wasm32"))]
use std::num::NonZeroU64;

/// Orderly's account reads never poll faster than once a second, however the
/// host scales the cadence.
const POLL_FLOOR: safe_cex_engine::PollTimerBounds = safe_cex_engine::PollTimerBounds {
    minimum_interval_ms: 1000.0,
    not_before_ms: f64::NEG_INFINITY,
};
const STALE_SNAPSHOT_LIMIT: u8 = 2;

pub enum Request {
    Info,
    Modes {
        rows: SnapshotBuilder<String, (String, MarginType)>,
        invalid: bool,
        revision: u64,
    },
    Positions {
        rows: Vec<Position>,
        invalid: bool,
        revision: u64,
        issued: u64,
        stamps: HashMap<String, (Option<u64>, u64)>,
        coverage: RowAdmission<String>,
        /// Each skipped row's symbol and PnL, as far as they parsed.
        skipped: Vec<(Option<String>, Option<f64>)>,
    },
    Orders {
        algo: bool,
        rows: Vec<Order>,
        proofs: HashMap<String, Proof>,
        invalid: bool,
        revision: u64,
        page: u32,
        seen: HashSet<String>,
        page_count: u32,
        stamps: HashMap<String, (Option<u64>, u64)>,
        coverage: RowAdmission<String>,
        empty_roots: HashSet<String>,
    },
}
impl Request {
    pub(crate) fn is_info(&self) -> bool {
        matches!(self, Self::Info)
    }
}
#[derive(Clone)]
pub struct Proof {
    pub mode: MarginType,
    pub amend: bool,
    /// Only an explicit standalone positional CLOSE_POSITION leg may be rebuilt.
    pub positional_repair: bool,
    pub close_compatible: bool,
    pub mode_known: bool,
}
struct MappedOrder<'r, 'a> {
    order: Order,
    row: &'r OrderRow<'a>,
    proof: Proof,
    seq: Option<u64>,
    timestamp: Option<u64>,
}

/// Validate native wire economics before any terminal or fill bookkeeping.
fn validate_execution_numbers(r: &OrderRow<'_>) -> Result<(), String> {
    fn walk(r: &OrderRow<'_>, depth: usize, nodes: &mut usize) -> Result<(), String> {
        *nodes += 1;
        if depth > 8 || *nodes > 1000 {
            return Err("Orderly algo tree exceeds depth or node limit".into());
        }
        if [r.price, r.quantity]
            .iter()
            .any(|n| !n.is_finite() || *n < 0.0)
            || [
                r.total_executed_quantity,
                r.executed,
                r.executed_quantity,
                r.executed_price,
                r.average_executed_price,
                r.trigger_price,
            ]
            .into_iter()
            .flatten()
            .any(|n| !n.0.is_finite() || n.0 < 0.0)
        {
            return Err("Orderly invalid execution quantity or price".into());
        }
        for child in &r.child_orders {
            walk(child, depth + 1, nodes)?;
        }
        Ok(())
    }
    walk(r, 0, &mut 0)
}

struct PreparedFill {
    total: Option<Cursor>,
    execution_id: String,
    #[cfg(not(target_arch = "wasm32"))]
    native_ids: [Option<String>; 2],
    delivery: Option<Fill>,
    /// The order's limit, for a price the report does not state itself.
    limit: Option<f64>,
}
#[cfg(not(target_arch = "wasm32"))]
struct StopFill {
    leaf_id: String,
    execution_ids: [Option<String>; 2],
    // Native executions after the first, each with its own last quantity (bounded).
    later_executions: Vec<([Option<String>; 2], Option<f64>)>,
    group_id: String,
    symbol: Option<String>,
    side: Option<OrderSide>,
    at: Option<NonZeroU64>,
    size: Option<f64>,
    cumulative: Option<f64>,
    last: Option<f64>,
    consistent: bool,
    closed_at: Option<NonZeroU64>,
    deliveries: TerminalDeliveries,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
struct TerminalDeliveries {
    references: Vec<[Option<String>; 2]>,
    identities: HashSet<String>,
}

#[cfg(not(target_arch = "wasm32"))]
impl TerminalDeliveries {
    fn observe(&mut self, ids: [Option<String>; 2], delivered: bool) -> bool {
        let trade = ids[0].as_ref().and_then(|trade| {
            self.references
                .iter()
                .position(|prior| prior[0].as_ref() == Some(trade))
        });
        let matching = trade.or_else(|| {
            let matched = ids[1].as_ref()?;
            let mut candidates = self
                .references
                .iter()
                .enumerate()
                .filter(|(_, prior)| prior[1].as_ref() == Some(matched));
            let (index, prior) = candidates.next()?;
            (candidates.next().is_none() && (prior[0].is_none() || ids[0].is_none()))
                .then_some(index)
        });
        if let Some(index) = matching {
            for (prior, incoming) in self.references[index].iter_mut().zip(ids) {
                if prior.is_none() {
                    *prior = incoming;
                }
            }
            return true;
        }
        if delivered && ids.iter().any(Option::is_some) {
            self.references.push(ids);
        }
        false
    }
}

/// Children whose delivery history was dropped. A report for one of them, or for an untracked
/// child no later than `forgotten_through` (undated included), is unknown: never delivered.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
struct RetiredStopFills {
    children: HashSet<String>,
    order: VecDeque<(String, Option<NonZeroU64>)>,
    forgotten_through: Option<u64>,
    // Retired closures with the engine time they retired. Hosts read the store once per coalesced
    // batch, so a closure stays published for a fixed time, never only until a later settlement.
    closures: VecDeque<(FilledStopGroup, f64)>,
}

#[cfg(not(target_arch = "wasm32"))]
impl RetiredStopFills {
    const CHILDREN: usize = 4096;
    const CLOSURES: usize = 256;
    const CLOSURE_RETENTION_MS: f64 = 10.0 * 60_000.0;

    fn expire_closures(&mut self, now: f64) {
        while self
            .closures
            .front()
            .is_some_and(|(_, retired_at)| now - retired_at > Self::CLOSURE_RETENTION_MS)
        {
            self.closures.pop_front();
        }
    }

    fn forget(&mut self, at: Option<NonZeroU64>) {
        let through = self.forgotten_through.get_or_insert(0);
        *through = (*through).max(at.map_or(0, NonZeroU64::get));
    }

    fn retire(&mut self, fill: &StopFill, closure: Option<FilledStopGroup>, now: f64) {
        if self.children.insert(fill.leaf_id.clone()) {
            self.order.push_back((fill.leaf_id.clone(), fill.at));
        }
        if self.order.len() > Self::CHILDREN
            && let Some((leaf, at)) = self.order.pop_front()
        {
            self.children.remove(&leaf);
            self.forget(at);
        }
        let Some(closure) = closure else {
            return;
        };
        self.closures.retain(|(prior, _)| *prior != closure);
        self.closures.push_back((closure, now));
        self.expire_closures(now);
        if self.closures.len() > Self::CLOSURES {
            self.closures.pop_front();
        }
    }

    fn unknown(&self, leaf: &str, at: Option<NonZeroU64>) -> bool {
        self.children.contains(leaf)
            || self
                .forgotten_through
                .is_some_and(|through| at.is_none_or(|at| at.get() <= through))
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl StopFill {
    fn scope(&self) -> Option<(&str, OrderSide)> {
        Some((self.symbol.as_deref()?, self.side?))
    }

    fn bind(&mut self, symbol: &str, side: OrderSide) {
        self.consistent &= self.symbol.as_deref().is_none_or(|prior| prior == symbol)
            && self.side.is_none_or(|prior| prior == side);
        self.symbol.get_or_insert_with(|| symbol.into());
        self.side.get_or_insert(side);
    }

    fn merge_quantity(prior: &mut Option<f64>, incoming: Option<f64>) -> bool {
        match (*prior, incoming) {
            (Some(a), Some(b)) => a == b,
            (None, Some(b)) => {
                *prior = Some(b);
                true
            }
            _ => true,
        }
    }

    const LATER_EXECUTIONS: usize = 64;

    fn quantities_agree(&self) -> bool {
        let total = self.cumulative.or(self.size);
        self.size
            .zip(self.cumulative)
            .is_none_or(|(size, total)| size == total)
            && std::iter::once(self.last)
                .chain(self.later_executions.iter().map(|(_, last)| *last))
                .all(|last| last.zip(total).is_none_or(|(last, total)| last <= total))
            && self.cumulative.is_none_or(|total| total > 0.0)
    }

    fn same_execution(known: &[Option<String>; 2], incoming: &[Option<String>; 2]) -> bool {
        known
            .iter()
            .zip(incoming)
            .any(|(known, incoming)| known.is_some() && known == incoming)
    }

    fn adopt_ids(known: &mut [Option<String>; 2], incoming: [Option<String>; 2]) {
        for (known, incoming) in known.iter_mut().zip(incoming) {
            if known.is_none() {
                *known = incoming;
            }
        }
    }

    fn merge(&mut self, incoming: Self) {
        self.consistent &= incoming.consistent && self.group_id == incoming.group_id;
        // Reports naming disjoint native executions each carry their own last quantity; copies of
        // one execution must agree on it.
        let identified = incoming.execution_ids.iter().any(Option::is_some);
        let later = self
            .later_executions
            .iter()
            .position(|(known, _)| Self::same_execution(known, &incoming.execution_ids));
        if identified
            && !Self::same_execution(&self.execution_ids, &incoming.execution_ids)
            && let Some(index) = later
        {
            let (ids, last) = &mut self.later_executions[index];
            Self::adopt_ids(ids, incoming.execution_ids);
            self.consistent &= Self::merge_quantity(last, incoming.last);
        } else if identified
            && self.execution_ids.iter().any(Option::is_some)
            && !Self::same_execution(&self.execution_ids, &incoming.execution_ids)
        {
            if self.later_executions.len() == Self::LATER_EXECUTIONS {
                self.later_executions.remove(0);
            }
            self.later_executions
                .push((incoming.execution_ids, incoming.last));
        } else {
            Self::adopt_ids(&mut self.execution_ids, incoming.execution_ids);
            self.consistent &= Self::merge_quantity(&mut self.last, incoming.last);
        }
        if let Some(symbol) = incoming.symbol {
            self.consistent &= self.symbol.as_ref().is_none_or(|prior| *prior == symbol);
            self.symbol.get_or_insert(symbol);
        }
        if let Some(side) = incoming.side {
            self.consistent &= self.side.is_none_or(|prior| prior == side);
            self.side.get_or_insert(side);
        }
        self.consistent &= Self::merge_quantity(&mut self.size, incoming.size);
        self.consistent &= Self::merge_quantity(&mut self.cumulative, incoming.cumulative);
        self.consistent &= self.quantities_agree();
        self.at = self.at.max(incoming.at);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn guarded_side(side: OrderSide) -> PositionSide {
    match side {
        OrderSide::Sell => PositionSide::Long,
        OrderSide::Buy => PositionSide::Short,
    }
}

struct PreparedExecution<'r, 'a> {
    root: Option<(String, OrderStatus, Option<u64>, u64)>,
    rows: PreparedRows<'r, 'a>,
    #[cfg(not(target_arch = "wasm32"))]
    sparse_stop_fill: Option<StopFill>,
}
struct SparseExecution {
    order: Order,
    fill: Option<PreparedFill>,
}

enum PreparedRows<'r, 'a> {
    Sparse {
        execution: Box<SparseExecution>,
        seq: Option<u64>,
        timestamp: u64,
    },
    Mapped(Vec<(MappedOrder<'r, 'a>, Option<PreparedFill>)>),
    StaleSparse,
    #[cfg(not(target_arch = "wasm32"))]
    SparseTerminalLeaf {
        id: String,
        seq: Option<u64>,
        timestamp: u64,
    },
}

/// Stored positions carry the unified symbol, which keeps any broker suffix.
fn position_key(native: &str) -> String {
    symbol(native).unwrap_or_else(|| native.into())
}
fn position_identity(item: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Identity<'a> {
        #[serde(borrow)]
        symbol: &'a str,
        #[serde(alias = "marginMode", default, borrow)]
        margin_mode: &'a str,
    }
    let row: Identity<'_> = serde_json::from_str(item).ok()?;
    let symbol = symbol(row.symbol)?;
    Some(if row.margin_mode == "ISOLATED" {
        format!("{symbol}:isolated")
    } else {
        symbol
    })
}
/// The root id of an order row too malformed to parse.
fn order_key(item: &str, algo: bool) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Identity {
        #[serde(alias = "orderId", default)]
        order_id: Id,
        #[serde(alias = "algoOrderId", default)]
        algo_order_id: Id,
    }
    let row: Identity = serde_json::from_str(item).ok()?;
    Some(if algo {
        row.algo_order_id.0
    } else {
        row.order_id.0
    })
}
fn order_lineages<'r, 'a>(
    root: &'r OrderRow<'a>,
    algo: bool,
) -> Result<Vec<Vec<&'r OrderRow<'a>>>, String> {
    fn walk<'r, 'a>(
        row: &'r OrderRow<'a>,
        lineage: &mut Vec<&'r OrderRow<'a>>,
        out: &mut Vec<Vec<&'r OrderRow<'a>>>,
        nodes: &mut usize,
        algo: bool,
    ) -> Result<(), String> {
        *nodes += 1;
        if lineage.len() > 8 || *nodes > 1000 {
            return Err("Orderly algo tree exceeds depth or node limit".into());
        }
        // The documented STOP response may carry an empty child_orders placeholder.
        if algo
            && row.algo_order_id.0.is_empty()
            && row.algo_type.is_empty()
            && row.kind.is_empty()
            && row.symbol.is_empty()
            && row.order_id.0.is_empty()
            && row.root_algo_order_id.0.is_empty()
            && row.side.is_empty()
            && row.status.is_empty()
            && row.algo_status.is_empty()
            && row.root_algo_status.is_empty()
            && row.quantity == 0.0
            && row.price == 0.0
            && row.trigger_price.is_none()
            && row.reduce_only.is_none()
            && row.client_order_id.is_none()
            && row.margin_mode.is_empty()
            && row.child_orders.is_empty()
        {
            return Ok(());
        }
        lineage.push(row);
        if !algo || !matches!(row.algo_type.as_ref(), "POSITIONAL_TP_SL" | "TP_SL") {
            out.push(lineage.clone());
        }
        if algo {
            for child in &row.child_orders {
                walk(child, lineage, out, nodes, true)?;
            }
        }
        lineage.pop();
        Ok(())
    }
    let mut out = vec![];
    walk(root, &mut vec![], &mut out, &mut 0, algo)?;
    Ok(out)
}

/// A TP/SL leg Orderly lists without having it: switched off, or never set. One waiting for its
/// BRACKET entry reads `is_activated: false` as well, but so does its container, and it has a price.
/// The stream sends a leg without its container; `listed` then tells whether its entry is an order.
fn switched_off(lineage: &[&OrderRow<'_>], listed: impl Fn(&str) -> bool) -> bool {
    let Some((leg, above)) = lineage.split_last() else {
        return false;
    };
    let waits = match above {
        [] => {
            let root = &leg.root_algo_order_id.0;
            root.is_empty() || *root == leg.algo_order_id.0 || listed(root)
        }
        // A pair that is no entry's own: it waits for nothing, even if it reads as off itself.
        [pair] if pair.algo_type == "POSITIONAL_TP_SL" => false,
        [.., container] => container.is_activated == Some(false),
    };
    matches!(leg.algo_type.as_ref(), "STOP_LOSS" | "TAKE_PROFIT")
        && leg.is_activated == Some(false)
        && (leg.trigger_price.is_none_or(|price| price.0 <= 0.0) || !waits && untouched(leg))
}

/// Neither ended nor filled in part, so its row reports nothing the store must hear of.
fn untouched(leg: &OrderRow<'_>) -> bool {
    let raw = raw_order_status(leg, true);
    let ended = status(raw).is_ok_and(|s| matches!(s, OrderStatus::Closed | OrderStatus::Canceled));
    let executed = [
        leg.total_executed_quantity,
        leg.executed,
        leg.executed_quantity,
    ];
    !ended
        && !matches!(raw, "PARTIAL_FILLED" | "PARTIALLY_FILLED" | "TRIGGERED")
        && !executed.iter().flatten().any(|n| n.0 > 0.0)
}

pub struct Account {
    pub credentials: Option<sign::Credentials>,
    pub socket: Connection,
    pub defaults: HashMap<String, MarginType>,
    /// Whether the account's margin modes were read. Orderly lists every symbol, so a symbol
    /// missing from a complete list is on Cross, its documented default.
    modes_read: bool,
    /// Symbols whose row in that list was unusable.
    modes_missing: HashSet<String>,
    pub leverage: HashMap<(String, bool), f64>,
    pub fallback_leverage: f64,
    pub algo_snapshots: u64,
    /// Positional pairs the last complete list showed with every leg switched off.
    pub(crate) empty_roots: HashSet<String>,
    pub positions_revision: u64,
    pub order_revisions: [u64; 2],
    pub settings_revision: u64,
    pub proofs: HashMap<String, Proof>,
    pub uncertain_placements: HashSet<String>,
    // A confirmed POST of our typed full-position payload is also provenance
    // when a later child-only stream omits immutable parent/type fields.
    pub created_pairs: HashMap<String, (String, OrderSide, MarginType)>,
    #[cfg(not(target_arch = "wasm32"))]
    stop_fills: VecDeque<StopFill>,
    #[cfg(not(target_arch = "wasm32"))]
    retired_stop_fills: RetiredStopFills,
    #[cfg(not(target_arch = "wasm32"))]
    stop_side_closes: VecDeque<(String, PositionSide, NonZeroU64)>,
    authenticated: bool,
    inflight: [bool; 4],
    loaded: [bool; 2],
    tick: Option<TimerId>,
    startup_retry: Option<TimerId>,
    ticks: u32,
    order_stamps: HashMap<String, (Option<u64>, u64)>,
    position_stamps: HashMap<String, (Option<u64>, u64)>,
    executions: HashSet<String>,
    execution_order: VecDeque<String>,
    totals: HashMap<String, Cursor>,
    terminal: HashSet<String>,
    terminal_order: VecDeque<String>,
    positions_guard: StaleGuard,
    positions_issued: u64,
}
#[cfg(all(test, not(target_arch = "wasm32")))]
impl Account {
    pub(crate) fn stop_evidence_len(&self) -> (usize, usize) {
        (
            self.stop_fills.len(),
            self.retired_stop_fills.children.len(),
        )
    }
}
impl Default for Account {
    fn default() -> Self {
        Self {
            credentials: None,
            socket: Connection::new(Some(10_000.0)),
            defaults: HashMap::new(),
            modes_read: false,
            modes_missing: HashSet::new(),
            leverage: HashMap::new(),
            fallback_leverage: 1.0,
            algo_snapshots: 0,
            empty_roots: HashSet::new(),
            positions_revision: 0,
            order_revisions: [0; 2],
            settings_revision: 0,
            proofs: HashMap::new(),
            uncertain_placements: HashSet::new(),
            created_pairs: HashMap::new(),
            #[cfg(not(target_arch = "wasm32"))]
            stop_fills: VecDeque::new(),
            #[cfg(not(target_arch = "wasm32"))]
            retired_stop_fills: RetiredStopFills::default(),
            #[cfg(not(target_arch = "wasm32"))]
            stop_side_closes: VecDeque::new(),
            authenticated: false,
            inflight: [false; 4],
            loaded: [false; 2],
            tick: None,
            startup_retry: None,
            ticks: 0,
            order_stamps: HashMap::new(),
            position_stamps: HashMap::new(),
            executions: HashSet::new(),
            execution_order: VecDeque::new(),
            totals: HashMap::new(),
            terminal: HashSet::new(),
            terminal_order: VecDeque::new(),
            positions_guard: StaleGuard::default(),
            positions_issued: 0,
        }
    }
}
pub fn margin(raw: &str) -> Result<MarginType, String> {
    match raw {
        "ISOLATED" => Ok(MarginType::Isolated),
        "CROSS" | "" => Ok(MarginType::Cross),
        _ => Err("Orderly invalid margin mode".into()),
    }
}

pub fn side(raw: &str) -> Result<OrderSide, String> {
    match raw {
        "BUY" => Ok(OrderSide::Buy),
        "SELL" => Ok(OrderSide::Sell),
        _ => Err("Orderly invalid order side".into()),
    }
}
pub fn status(raw: &str) -> Result<OrderStatus, String> {
    match raw {
        "NEW" | "REPLACED" | "PARTIAL_FILLED" | "PARTIALLY_FILLED" | "PENDING_NEW" => {
            Ok(OrderStatus::Open)
        }
        "FILLED" => Ok(OrderStatus::Closed),
        "CANCELLED" | "CANCELED" | "REJECTED" | "EXPIRED" => Ok(OrderStatus::Canceled),
        _ => Err(format!("Orderly unknown order status {raw}")),
    }
}
fn raw_order_status<'r>(row: &'r OrderRow<'_>, algo: bool) -> &'r str {
    if algo && !row.algo_status.is_empty() {
        &row.algo_status
    } else {
        &row.status
    }
}
fn stamp_newer(prior: Option<&(Option<u64>, u64)>, seq: Option<u64>, ts: u64) -> bool {
    prior.is_none_or(|(old_seq, old_ts)| match (*old_seq, seq) {
        (Some(old), Some(new)) => new > old,
        _ => ts >= *old_ts,
    })
}
fn snapshot_older(prior: Option<&(Option<u64>, u64)>, new: (Option<u64>, u64)) -> bool {
    prior.is_some_and(|old| match (old.0, new.0) {
        (Some(a), Some(b)) => b < a,
        _ => new.1 > 0 && new.1 < old.1,
    })
}
fn merge_stamp(
    stamps: &mut HashMap<String, (Option<u64>, u64)>,
    id: String,
    new: (Option<u64>, u64),
) {
    let previous = stamps.get(&id).copied();
    stamps.insert(
        id,
        (
            new.0.or(previous.and_then(|p| p.0)),
            new.1.max(previous.map_or(0, |p| p.1)),
        ),
    );
}

impl Orderly {
    /// Every private account read is signed by the installed provider over the
    /// Primary identity's refs; the venue never holds signing material for it.
    pub(crate) fn signed(&self) -> bool {
        !self.options.public_data_only && self.options.identities.primary.is_some()
    }
    /// Orderly has one account key: every signed read selects the Primary.
    pub(crate) fn read_selection(
        &self,
    ) -> Result<SelectedRead, safe_cex_engine::credential_selection::CredentialUnavailable> {
        let slots = safe_cex_engine::credential_selection::Slots::new(
            self.options
                .identities
                .primary
                .clone()
                .filter(|_| !self.options.public_data_only),
            None,
            safe_cex_engine::credential_selection::SlotPolicy {
                secondary_requires_primary: true,
            },
        );
        SelectedRead::select(&slots, ReadRole::Read { scope: None })
    }
    /// One Background read per account leg; the native revision checks stay
    /// the join. A refused selection, admission or queue settles the leg
    /// through `account_failed` before any send.
    fn private_read(&mut self, cx: &mut Cx<'_, Pending>, path: String, request: Request) {
        let read = match SelectedRead::background(
            cx,
            self.read_selection(),
            ReadPolicy {
                timeout_ms: 20_000,
                pacing: None,
                retry: RetryPolicy::Never,
            },
        ) {
            Ok(read) => read,
            Err(BackgroundReadError::Selection(_)) => {
                return self.account_failed(cx, request, "Orderly credentials unavailable");
            }
            Err(BackgroundReadError::Admission(error)) => {
                let error = error.read_venue_error().message;
                return self.account_failed(cx, request, &error);
            }
        };
        let stream = !request.is_info();
        let origin = self.rest();
        let account = self.options.application_id.clone().unwrap_or_default();
        if let Err((Pending::Account(_, request), error)) = read.queue(
            cx,
            ReadRequest {
                method: Method::Get,
                url: format!("{origin}{path}"),
                body: None,
                stream: stream.then_some(ArrayAt::Path(&["data", "rows"])),
            },
            |identity| {
                Box::new(sign::Http::new(
                    identity.clone(),
                    &account,
                    Method::Get,
                    origin,
                    &path,
                ))
            },
            |read| Pending::Account(read, request),
        ) {
            let error = error.read_venue_error().message;
            self.account_failed(cx, request, &error);
        }
    }
    pub(crate) fn initialize_account(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.signed() {
            self.seed(cx, Seed::Markets);
            return;
        }
        let credentials = sign::Credentials::new(
            self.options.key.as_deref().unwrap_or(""),
            self.options.secret.as_deref().unwrap_or(""),
            self.options.application_id.as_deref().unwrap_or(""),
        );
        match credentials {
            Ok(c) => {
                self.account.credentials = Some(c);
                self.account_read(cx, Request::Info);
            }
            Err(e) => cx.notice(Level::Error, code::CONFIG_INVALID, e),
        }
    }
    pub(crate) fn account_start(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.credentials.is_none() {
            cx.store.set_orders(vec![]);
            cx.store.set_positions(vec![]);
            cx.store.set_balance(Default::default());
            return;
        }
        cx.store.retain_position_ids();
        cx.store.set_hedged(false);
        self.read_modes(cx);
    }
    pub(crate) fn read_modes(&mut self, cx: &mut Cx<'_, Pending>) {
        self.account_read(
            cx,
            Request::Modes {
                rows: SnapshotBuilder::default(),
                invalid: false,
                revision: self.account.settings_revision,
            },
        );
    }
    fn private_url(&self) -> String {
        let host = if self.options.testnet {
            "testnet-ws-private-evm.orderly.org"
        } else {
            "ws-private-evm.orderly.org"
        };
        format!(
            "wss://{host}/v2/ws/private/stream/{}",
            self.options.application_id.as_deref().unwrap_or_default()
        )
    }
    fn account_ready(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.socket.socket.is_none() {
            self.private_connect(cx);
        }
        let symbols: Vec<_> = cx
            .store
            .markets()
            .iter()
            .map(|m| m.symbol.clone())
            .collect();
        for s in symbols {
            self.sync_setting(cx, &s);
        }
        self.account_poll(cx, true);
        if self.account.tick.is_none() {
            self.account.tick =
                Some(cx.set_poll_timer_with_bounds(self.poll_interval(), POLL_FLOOR));
        }
    }
    fn poll_interval(&self) -> f64 {
        safe_cex_engine::engine::bounded_tick_interval(self.options.tick_interval.unwrap_or(2000.0))
    }
    pub(crate) fn sync_setting(&self, cx: &mut Cx<'_, Pending>, symbol: &str) {
        let mode = self.selected_mode(cx, symbol);
        let leverage = self
            .account
            .leverage
            .get(&(symbol.into(), mode == MarginType::Isolated))
            .copied()
            .unwrap_or(self.account.fallback_leverage);
        cx.store.update_setting(symbol, |s| {
            s.margin_type = Some(mode);
            s.leverage = leverage;
        });
    }
    /// The symbol's margin mode is not known, so `selected_mode` would be a guess.
    pub(crate) fn mode_unread(&self, symbol: &str) -> bool {
        self.native.contains_key(symbol)
            && !self.account.defaults.contains_key(symbol)
            && (!self.account.modes_read || self.account.modes_missing.contains(symbol))
    }
    pub(crate) fn selected_mode(&self, cx: &Cx<'_, Pending>, symbol: &str) -> MarginType {
        if let Some(m) = self.account.defaults.get(symbol) {
            return *m;
        }
        let mut rows = cx
            .store
            .positions()
            .iter()
            .filter(|p| p.symbol == symbol && p.contracts > 0.0);
        let first = rows
            .next()
            .and_then(|p| p.margin_type)
            .unwrap_or(MarginType::Cross);
        if rows.all(|p| p.margin_type == Some(first)) {
            first
        } else {
            MarginType::Cross
        }
    }
    pub(crate) fn account_poll(&mut self, cx: &mut Cx<'_, Pending>, orders: bool) {
        if !self.account.inflight[1] {
            self.account.inflight[1] = true;
            self.account.positions_issued += 1;
            self.account_read(
                cx,
                Request::Positions {
                    rows: vec![],
                    invalid: false,
                    revision: self.account.positions_revision,
                    issued: self.account.positions_issued,
                    stamps: HashMap::new(),
                    coverage: RowAdmission::default(),
                    skipped: Vec::new(),
                },
            );
        }
        if orders {
            for algo in [false, true] {
                let i = algo as usize;
                if !self.account.inflight[2 + i] {
                    self.account.inflight[2 + i] = true;
                    self.account_read(
                        cx,
                        Request::Orders {
                            algo,
                            rows: vec![],
                            proofs: HashMap::new(),
                            invalid: false,
                            revision: self.account.order_revisions[i],
                            page: 1,
                            seen: HashSet::new(),
                            page_count: 0,
                            stamps: HashMap::new(),
                            coverage: RowAdmission::default(),
                            empty_roots: HashSet::new(),
                        },
                    );
                }
            }
        }
    }
    pub(crate) fn account_after_uncertain_write(&mut self, cx: &mut Cx<'_, Pending>) {
        self.account.positions_revision += 1;
        for revision in &mut self.account.order_revisions {
            *revision += 1;
        }
        self.account.inflight[1..].fill(false);
        self.account_poll(cx, true);
    }
    fn account_read(&mut self, cx: &mut Cx<'_, Pending>, request: Request) {
        let path = match &request {
            Request::Info => "/v1/client/info".to_owned(),
            Request::Modes { .. } => "/v1/client/margin_modes".to_owned(),
            Request::Positions { .. } => "/v1/positions".to_owned(),
            Request::Orders { algo, page, .. } => format!(
                "/v1/{}orders?status=INCOMPLETE&page={page}&size=500",
                if *algo { "algo/" } else { "" }
            ),
        };
        self.private_read(cx, path, request);
    }
    pub(crate) fn position(
        &self,
        cx: &Cx<'_, Pending>,
        r: &PositionRow<'_>,
    ) -> Result<Option<Position>, String> {
        let Some(symbol) = symbol(&r.symbol).filter(|s| cx.store.market(s).is_some()) else {
            return if r.position_qty == 0.0 {
                Ok(None)
            } else {
                Err(
                    "Orderly owned position market unavailable; preserving previous snapshot"
                        .into(),
                )
            };
        };
        let mode = margin(&r.margin_mode)?;
        let mark = if r.position_qty == 0.0 {
            0.0
        } else {
            Some(r.mark_price)
                .filter(|price| price.is_finite() && *price > 0.0)
                .or_else(|| {
                    cx.store.ticker(&symbol).and_then(|ticker| {
                        [ticker.mark, ticker.last]
                            .into_iter()
                            .find(|price| price.is_finite() && *price > 0.0)
                    })
                })
                .ok_or_else(|| {
                    "Orderly position mark unavailable; preserving previous positions and valuation"
                        .to_string()
                })?
        };
        let leverage = if r.leverage > 0.0 {
            r.leverage
        } else if r.imr > 0.0 {
            1.0 / r.imr
        } else {
            self.account
                .leverage
                .get(&(symbol.clone(), mode == MarginType::Isolated))
                .copied()
                .unwrap_or(self.account.fallback_leverage)
        };
        let size = r.position_qty.abs();
        let notional = size * mark;
        Ok(Some(Position {
            id: format!(
                "{symbol}{}",
                if mode == MarginType::Isolated {
                    ":isolated"
                } else {
                    ""
                }
            ),
            symbol,
            side: if r.position_qty >= 0.0 {
                PositionSide::Long
            } else {
                PositionSide::Short
            },
            entry_price: r.average_open_price,
            notional,
            leverage,
            margin_type: Some(mode),
            position_mode: Some(PositionMode::Oneway),
            unrealized_pnl: safe_cex_engine::num::round_half_up(
                (mark - r.average_open_price) * r.position_qty * 100.0,
            ) / 100.0,
            realized_pnl: None,
            contracts: size,
            liquidation_price: r.est_liq_price,
            margin_size: Some(if r.margin > 0.0 {
                r.margin
            } else if leverage > 0.0 {
                notional / leverage
            } else {
                0.0
            }),
            last_update: Some(cx.now),
        }))
    }
    /// Maps a root and its algo children; working ids on unknown markets go to `unknown`.
    fn orders<'r, 'a>(
        &self,
        cx: &Cx<'_, Pending>,
        r: &'r OrderRow<'a>,
        algo: bool,
        unknown: &mut Vec<String>,
    ) -> Result<Vec<MappedOrder<'r, 'a>>, String> {
        let mut out = vec![];
        let mut ids = HashSet::new();
        let listed = |id: &str| cx.store.order(id).is_some();
        for lineage in order_lineages(r, algo)? {
            let row = *lineage.last().unwrap();
            if algo && switched_off(&lineage, listed) {
                continue;
            }
            let native = lineage
                .iter()
                .rev()
                .find(|r| !r.symbol.is_empty())
                .map(|r| r.symbol.as_ref())
                .unwrap_or("");
            let Some(symbol) = symbol(native) else {
                continue;
            };
            if cx.store.market(&symbol).is_none() {
                let raw = lineage
                    .iter()
                    .rev()
                    .map(|r| raw_order_status(r, algo))
                    .find(|s| !s.is_empty())
                    .unwrap_or("");
                let final_status = status(raw)
                    .is_ok_and(|s| matches!(s, OrderStatus::Closed | OrderStatus::Canceled))
                    || status(raw).is_ok_and(|s| s == OrderStatus::Open)
                        && lineage.iter().any(|r| {
                            status(&r.root_algo_status).is_ok_and(|s| {
                                matches!(s, OrderStatus::Closed | OrderStatus::Canceled)
                            })
                        });
                if !final_status {
                    unknown.push(if algo {
                        row.algo_order_id.0.clone()
                    } else {
                        row.order_id.0.clone()
                    });
                }
                continue;
            }
            if lineage
                .iter()
                .any(|r| !r.symbol.is_empty() && r.symbol != native)
            {
                return Err("Orderly algo symbol identity mismatch".into());
            }
            let id = if algo {
                &row.algo_order_id.0
            } else {
                &row.order_id.0
            };
            if id.is_empty() || id == "0" || !ids.insert(id.clone()) {
                return Err("Orderly missing or duplicate order ID".into());
            }
            let protective = matches!(
                row.algo_type.as_ref(),
                "STOP_LOSS" | "TAKE_PROFIT" | "TRAILING_STOP"
            );
            let reduce_only = row
                .reduce_only
                .or_else(|| {
                    lineage
                        .iter()
                        .rev()
                        .skip(1)
                        .find(|r| r.algo_type != "BRACKET" && r.reduce_only.is_some())
                        .and_then(|r| r.reduce_only)
                })
                .unwrap_or(protective);
            let raw_kind = if !algo || row.algo_type == "BRACKET" {
                row.kind.as_ref()
            } else {
                row.algo_type.as_ref()
            };
            let (kind, tif) = match raw_kind {
                "LIMIT" => (OrderType::Limit, Some(TimeInForce::GoodTillCancel)),
                "MARKET" => (OrderType::Market, None),
                "POST_ONLY" => (OrderType::Limit, Some(TimeInForce::PostOnly)),
                "IOC" => (OrderType::Limit, Some(TimeInForce::ImmediateOrCancel)),
                "FOK" => (OrderType::Limit, Some(TimeInForce::FillOrKill)),
                "STOP" if reduce_only => (OrderType::StopLoss, None),
                "STOP" => (OrderType::Conditional, None),
                "STOP_LOSS" => (OrderType::StopLoss, None),
                "TAKE_PROFIT" => (OrderType::TakeProfit, None),
                "TRAILING_STOP" => (OrderType::TrailingStopLoss, None),
                _ => return Err("Orderly unsupported order type".into()),
            };
            let triggered = algo && row.algo_type != "BRACKET";
            if triggered && row.trigger_price.is_none() && row.algo_type != "TRAILING_STOP" {
                return Err("Orderly missing algo trigger price".into());
            }
            if triggered
                && !matches!(
                    row.trigger_price_type.as_ref(),
                    "" | "MARK_PRICE" | "USELESS"
                )
            {
                return Err("Orderly unsupported algo trigger source".into());
            }
            let filled = row
                .total_executed_quantity
                .or(row.executed)
                .map_or(0.0, |n| n.0);
            // Finite TP_SL quantities may be declared on the container. They must
            // never be inferred to mean a full-position CLOSE_POSITION leg.
            let amount = if algo && row.kind != "CLOSE_POSITION" && row.quantity == 0.0 {
                lineage
                    .iter()
                    .rev()
                    .skip(1)
                    .find(|r| r.algo_type == "TP_SL")
                    .map_or(row.quantity, |r| r.quantity)
            } else {
                row.quantity
            };
            if amount < 0.0 || filled < 0.0 {
                return Err("Orderly invalid quantity".into());
            }
            let parent = lineage
                .iter()
                .rev()
                .find(|r| !r.root_algo_order_id.0.is_empty() && r.root_algo_order_id.0 != "0")
                .map(|r| r.root_algo_order_id.0.clone())
                .unwrap_or_else(|| r.algo_order_id.0.clone());
            if algo && (parent.is_empty() || parent == "0") {
                return Err("Orderly missing algo root identity".into());
            }
            if algo
                && lineage.iter().any(|r| {
                    !r.root_algo_order_id.0.is_empty()
                        && r.root_algo_order_id.0 != "0"
                        && r.root_algo_order_id.0 != parent
                })
            {
                return Err("Orderly conflicting algo root identity".into());
            }
            let mut raw_status = lineage
                .iter()
                .rev()
                .map(|r| raw_order_status(r, algo))
                .find(|s| !s.is_empty())
                .unwrap_or("");
            if status(raw_status).is_ok_and(|s| s == OrderStatus::Open) {
                // A final root closes stale NEW children, while explicit child
                // terminal states (e.g. CANCELLED below FILLED) take precedence.
                if let Some(final_root) = lineage
                    .iter()
                    .rev()
                    .map(|r| r.root_algo_status.as_ref())
                    .find(|s| {
                        status(s)
                            .is_ok_and(|s| matches!(s, OrderStatus::Closed | OrderStatus::Canceled))
                    })
                {
                    raw_status = final_root;
                }
            }
            let tif = match row.time_in_force.as_ref() {
                "IOC" => Some(TimeInForce::ImmediateOrCancel),
                "FOK" => Some(TimeInForce::FillOrKill),
                "POST_ONLY" => Some(TimeInForce::PostOnly),
                _ => tif,
            };
            let raw_mode = lineage
                .iter()
                .rev()
                .find(|r| !r.margin_mode.is_empty())
                .map(|r| r.margin_mode.as_ref())
                .unwrap_or("");
            let side_ = side(
                lineage
                    .iter()
                    .rev()
                    .find(|r| !r.side.is_empty())
                    .map(|r| r.side.as_ref())
                    .unwrap_or(""),
            )?;
            let created = self
                .account
                .created_pairs
                .get(&parent)
                .filter(|(s, side, _)| *s == symbol && *side == side_);
            let previous = self.account.proofs.get(id).filter(|_| {
                cx.store.orders().iter().any(|old| {
                    old.id == *id
                        && old.parent_id.as_ref() == Some(&parent)
                        && old.symbol == symbol
                        && old.side == side_
                        && old.kind == kind
                })
            });
            let prior = previous.filter(|p| p.positional_repair);
            let mode = if raw_mode.is_empty() {
                previous
                    .filter(|p| p.mode_known)
                    .map(|p| p.mode)
                    .or_else(|| created.map(|(_, _, mode)| *mode))
                    .unwrap_or(MarginType::Cross)
            } else {
                margin(raw_mode)?
            };
            let mode_known =
                !raw_mode.is_empty() || created.is_some() || previous.is_some_and(|p| p.mode_known);
            let rest_positional = row.kind == "CLOSE_POSITION"
                && row.reduce_only == Some(true)
                && matches!(raw_mode, "CROSS" | "ISOLATED")
                && lineage
                    .iter()
                    .any(|r| r.algo_type == "POSITIONAL_TP_SL" && r.algo_order_id.0 == parent);
            let close_compatible = algo
                && protective
                && row.algo_type != "TRAILING_STOP"
                && matches!(row.kind.as_ref(), "" | "CLOSE_POSITION")
                && row.reduce_only != Some(false)
                && (rest_positional || previous.is_none_or(|p| p.close_compatible))
                && lineage.iter().all(|r| {
                    r.algo_type != "BRACKET"
                        && r.algo_type != "TP_SL"
                        && (r.margin_mode.is_empty()
                            || margin(&r.margin_mode).is_ok_and(|m| m == mode))
                });
            let positional_repair = close_compatible
                && (rest_positional
                    || created.is_some_and(|(_, _, m)| *m == mode)
                    || prior.is_some_and(|p| p.mode == mode));
            let seq = lineage.iter().rev().find_map(|r| r.seq);
            let timestamp = lineage.iter().rev().find_map(|r| r.timestamp);
            // Every algo row names its root, so the parent alone does not tell a position's own stop from one
            // attached to a BRACKET entry (TEAL-936). Unmarked when no message has shown what the root is.
            let standalone = algo
                && reduce_only
                && matches!(
                    kind,
                    OrderType::StopLoss | OrderType::TakeProfit | OrderType::TrailingStopLoss
                )
                && lineage.iter().all(|r| r.algo_type != "BRACKET")
                && (cx.store.order(id).is_some_and(|old| {
                    old.extra.as_ref().and_then(|e| e.stop_scope) == Some(StopScope::Standalone)
                })
                    // an update that names no root falls back to its own id, which proves nothing
                    || lineage.iter().any(|r| r.root_algo_order_id.0 == parent)
                        && (lineage[0].algo_order_id.0 == parent || created.is_some()));
            out.push(MappedOrder {
                order: Order {
                    id: id.clone(),
                    parent_id: algo.then_some(parent),
                    symbol,
                    status: status(raw_status)?,
                    kind,
                    side: side_,
                    price: row.display_price(side_),
                    amount,
                    filled,
                    remaining: (amount - filled).max(0.0),
                    reduce_only,
                    close: None,
                    client_order_id: row.client_order_id.as_ref().map(|s| s.to_string()),
                    time_in_force: tif,
                    last_update: cx.now,
                    trigger_type: triggered.then_some(StopTriggerType::MarkPrice),
                    take_profit: None,
                    stop_loss: None,
                    extra: standalone.then(|| OrderExtra {
                        stop_scope: Some(StopScope::Standalone),
                        ..Default::default()
                    }),
                },
                row,
                proof: Proof {
                    mode,
                    amend: false,
                    positional_repair,
                    close_compatible,
                    mode_known,
                },
                seq,
                timestamp,
            });
        }
        Ok(out)
    }
    fn proof(&self, cx: &Cx<'_, Pending>, item: &str) -> Option<(String, Proof)> {
        let r: RestProof<'_> = serde_json::from_str(item).ok()?;
        let symbol = symbol(&r.symbol)?;
        let market = cx.store.market(&symbol)?;
        let valid = r.kind == "LIMIT"
            && r.status == "NEW"
            && matches!(r.side.as_ref(), "BUY" | "SELL")
            && r.order_id.0 != "0"
            && r.price > 0.0
            && r.quantity > 0.0
            && r.visible_quantity == r.quantity
            && r.total_executed_quantity == 0.0
            && r.executed.is_none_or(|n| n == 0.0)
            && r.executed_quantity.is_none_or(|n| n == 0.0)
            && matches!(r.margin_mode.as_ref(), "CROSS" | "ISOLATED")
            && matches!(r.time_in_force.as_ref(), "" | "GTC")
            && r.trigger_price.is_none()
            && r.algo_order_id.is_none()
            && r.root_algo_order_id.is_none()
            && r.algo_type.is_empty()
            && safe_cex_engine::num::adjust(r.price, market.precision.price) == r.price
            && safe_cex_engine::num::adjust(r.quantity, market.precision.amount) == r.quantity;
        let _reduce_only = r.reduce_only;
        Some((
            r.order_id.0,
            Proof {
                mode: margin(&r.margin_mode).ok()?,
                amend: valid,
                positional_repair: false,
                close_compatible: false,
                mode_known: true,
            },
        ))
    }
    pub(crate) fn account_item(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &mut Request,
        item: &str,
    ) {
        let result: Result<(), String> = (|| {
            match request {
                Request::Info => {}
                Request::Modes { rows, .. } => {
                    let mapped = serde_json::from_str::<ModeRow<'_>>(item)
                        .ok()
                        .and_then(|r| {
                            Some((symbol(&r.symbol)?, margin(&r.default_margin_mode).ok()?))
                        });
                    if let Some(mapped) = mapped {
                        rows.push(mapped);
                    } else {
                        #[derive(serde::Deserialize)]
                        struct Identity<'a> {
                            #[serde(default, borrow)]
                            symbol: Option<std::borrow::Cow<'a, str>>,
                        }
                        let key = serde_json::from_str::<Identity<'_>>(item)
                            .ok()
                            .and_then(|r| r.symbol.as_deref().and_then(symbol));
                        rows.skip(
                            cx,
                            key,
                            Level::Warn,
                            "Orderly skipped malformed margin-mode row",
                        );
                    }
                }
                Request::Positions {
                    rows,
                    stamps,
                    coverage,
                    skipped,
                    ..
                } => {
                    cx.store.invalidate_positions();
                    let (symbol, pnl) = match serde_json::from_str::<PositionRow<'_>>(item) {
                        Ok(r) => match self.position(cx, &r) {
                            Ok(Some(p)) => {
                                stamps.insert(p.id.clone(), (r.seq, r.timestamp.unwrap_or(0)));
                                rows.push(p);
                                return Ok(());
                            }
                            // A flat row closes its symbol even when its mode is unknown.
                            Ok(None) => return Ok(()),
                            Err(_) if r.position_qty == 0.0 => return Ok(()),
                            Err(_) => (
                                Some(position_key(&r.symbol)),
                                Some(r.mark_price)
                                    .filter(|price| price.is_finite() && *price > 0.0)
                                    .map(|mark| {
                                        safe_cex_engine::num::round_half_up(
                                            (mark - r.average_open_price) * r.position_qty * 100.0,
                                        ) / 100.0
                                    }),
                            ),
                        },
                        Err(_) => {
                            #[derive(serde::Deserialize)]
                            struct Identity<'a> {
                                #[serde(borrow)]
                                symbol: std::borrow::Cow<'a, str>,
                                #[serde(alias = "positionQty", default, borrow)]
                                position_qty: Option<&'a serde_json::value::RawValue>,
                            }
                            #[derive(serde::Deserialize)]
                            struct Qty(#[serde(deserialize_with = "number")] f64);
                            if let Ok(r) = serde_json::from_str::<Identity<'_>>(item) {
                                let flat = r.position_qty.is_some_and(|raw| {
                                    serde_json::from_str::<Qty>(raw.get())
                                        .is_ok_and(|qty| qty.0 == 0.0)
                                });
                                if flat {
                                    return Ok(());
                                }
                                (Some(position_key(&r.symbol)), None)
                            } else {
                                (None, None)
                            }
                        }
                    };
                    let missing = (symbol.clone())
                        .filter(|symbol| cx.store.market(symbol).is_none())
                        .unwrap_or_default();
                    skipped.push((symbol.clone(), pnl));
                    let message = match &symbol {
                        Some(symbol) => format!("Orderly skipped unmappable position {symbol}"),
                        None => "Orderly skipped unmappable position without a symbol".into(),
                    };
                    coverage.skip_in(cx, symbol, &missing, Level::Warn, message);
                }
                Request::Orders {
                    algo,
                    rows,
                    proofs,
                    page,
                    seen,
                    page_count,
                    stamps,
                    coverage,
                    empty_roots,
                    ..
                } => {
                    *page_count += 1;
                    let parsed = serde_json::from_str::<OrderRow<'_>>(item);
                    let key = match &parsed {
                        Ok(r) if *algo => r.algo_order_id.0.clone(),
                        Ok(r) => r.order_id.0.clone(),
                        Err(_) => order_key(item, *algo).unwrap_or_default(),
                    };
                    let key = (!key.is_empty() && key != "0").then_some(key);
                    if let Some(key) = &key
                        && !seen.insert(key.clone())
                    {
                        return Err("Orderly repeated order page".into());
                    }
                    let mut unknown = vec![];
                    let mapped = parsed
                        .as_ref()
                        .ok()
                        .and_then(|r| self.orders(cx, r, *algo, &mut unknown).ok());
                    let Some(mapped) = mapped else {
                        let message = match &key {
                            Some(key) => format!("Orderly skipped unmappable order {key}"),
                            None => "Orderly skipped unmappable order without an id".into(),
                        };
                        let unidentified = key.is_none();
                        coverage.skip(cx, key, Level::Warn, message);
                        if unidentified {
                            // Numeric ids cannot collide with this page-position census key.
                            seen.insert(format!("row:{page}:{page_count}"));
                        }
                        return Ok(());
                    };
                    for id in unknown {
                        let message = format!("Orderly skipped order {id} on an unknown market");
                        coverage.skip(cx, Some(id), Level::Warn, message);
                    }
                    if let Ok(root) = &parsed
                        && *algo
                        && root.algo_type == "POSITIONAL_TP_SL"
                        && !root.child_orders.is_empty()
                        && (root.child_orders.iter())
                            .all(|leg| switched_off(&[root, leg], |_| false) && untouched(leg))
                    {
                        empty_roots.insert(root.algo_order_id.0.clone());
                    }
                    if let Some((id, proof)) = self.proof(cx, item).filter(|_| !*algo) {
                        proofs.insert(id, proof);
                    }
                    for mapped in mapped {
                        let o = mapped.order;
                        if rows.iter().any(|prior| prior.id == o.id) {
                            return Err("Orderly duplicate order across roots".into());
                        }
                        if *algo {
                            proofs.insert(o.id.clone(), mapped.proof);
                        }
                        stamps.insert(o.id.clone(), (mapped.seq, mapped.timestamp.unwrap_or(0)));
                        rows.push(o);
                    }
                }
            }
            Ok(())
        })();
        if let Err(e) = result {
            match request {
                Request::Modes { invalid, .. }
                | Request::Positions { invalid, .. }
                | Request::Orders { invalid, .. } => *invalid = true,
                Request::Info => {}
            };
            cx.notice(Level::Error, code::STREAM_MALFORMED, e);
        }
    }
    pub(crate) fn account_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        let parsed = checked(response);
        if let Err(e) = parsed {
            if request.is_info()
                && (400..500).contains(&response.status)
                && !matches!(response.status, 408 | 429)
            {
                let refused =
                    safe_cex_engine::VenueError::new("Orderly API key expired or rejected")
                        .kind(safe_cex_engine::ErrorKind::AuthInvalid);
                if !cx.startup_read_refused(&refused) {
                    cx.notice(Level::Error, code::AUTH_REJECTED, &refused.message);
                }
                cx.deactivate();
                return;
            }
            self.account_failed(cx, request, &e);
            return;
        }
        let rest = parsed.unwrap();
        let Some(data) = rest.data.map(|d| d.get()) else {
            self.account_failed(cx, request, "Orderly missing account response data");
            return;
        };
        match request {
            Request::Info => {
                let Ok(info) = serde_json::from_str::<Info>(data) else {
                    self.account_failed(cx, Request::Info, "Orderly invalid account info");
                    return;
                };
                self.account.fallback_leverage = if info.max_leverage > 0.0 {
                    info.max_leverage
                } else {
                    20.0
                };
                self.seed(cx, Seed::Markets);
            }
            Request::Modes {
                rows,
                invalid,
                revision,
            } => {
                if revision != self.account.settings_revision && self.modes_awaited() {
                    // A setting changed meanwhile, and an order waits for the answer.
                    self.read_modes(cx);
                    return;
                }
                if !invalid && revision == self.account.settings_revision {
                    self.account.modes_read = true;
                    self.account.modes_missing = (self.native.keys())
                        .filter(|symbol| !rows.allows_absence(symbol))
                        .cloned()
                        .collect();
                    let current = std::mem::take(&mut self.account.defaults);
                    self.account.defaults = rows
                        .commit(current, |row| row.0.clone())
                        .into_iter()
                        .collect();
                }
                self.account_ready(cx);
                self.modes_answered(cx);
            }
            Request::Positions {
                mut rows,
                invalid,
                revision,
                issued,
                stamps,
                coverage,
                skipped,
            } => {
                self.account.inflight[1] = false;
                if invalid {
                    return;
                }
                let current = revision == self.account.positions_revision;
                if !self
                    .account
                    .positions_guard
                    .admit_issued(current, issued, STALE_SNAPSHOT_LIMIT)
                {
                    return;
                }
                let Ok(meta) = serde_json::from_str::<PositionMeta>(data) else {
                    cx.notice(
                        Level::Error,
                        code::STREAM_MALFORMED,
                        "Orderly invalid collateral response",
                    );
                    return;
                };
                let kept = cx
                    .store
                    .positions()
                    .iter()
                    .filter(|p| {
                        !coverage.allows_absence(&p.symbol) && !rows.iter().any(|q| q.id == p.id)
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                rows.extend(kept);
                // Collateral is a native aggregate; its PnL split sums the rows plus
                // retained copies, plus each skipped row with no copy. A skipped row
                // with neither a copy nor a known PnL leaves the split unknown.
                let skipped_pnl = skipped.iter().try_fold(0.0, |sum, (symbol, pnl)| {
                    if symbol
                        .as_ref()
                        .is_some_and(|symbol| rows.iter().any(|p| &p.symbol == symbol))
                    {
                        Some(sum)
                    } else {
                        pnl.map(|pnl| sum + pnl)
                    }
                });
                let balance = skipped_pnl.map(|skipped_pnl| {
                    let upnl = safe_cex_engine::num::round_half_up(
                        (skipped_pnl + rows.iter().map(|p| p.unrealized_pnl).sum::<f64>()) * 100.0,
                    ) / 100.0;
                    Balance {
                        total: meta.total_collateral_value - upnl,
                        free: meta.free_collateral,
                        used: meta.total_collateral_value - meta.free_collateral - upnl,
                        upnl,
                    }
                });
                // Positions are pushed, so a stale read only commits the REST-only
                // balance; stale rows could drop a position opened mid-read.
                if !current {
                    if let Some(balance) = balance {
                        cx.store.set_balance(balance);
                    }
                    self.account_poll(cx, false);
                    return;
                }
                if stamps
                    .iter()
                    .any(|(id, new)| snapshot_older(self.account.position_stamps.get(id), *new))
                {
                    return;
                }
                for p in &rows {
                    if let Some(m) = p.margin_type {
                        self.account
                            .leverage
                            .insert((p.symbol.clone(), m == MarginType::Isolated), p.leverage);
                    }
                }
                for (id, new) in stamps {
                    merge_stamp(&mut self.account.position_stamps, id, new);
                }
                #[cfg(not(target_arch = "wasm32"))]
                let mut closed: HashSet<_> = cx
                    .store
                    .positions()
                    .iter()
                    .filter(|old| old.contracts != 0.0 || old.notional != 0.0)
                    .filter(|old| {
                        !rows.iter().any(|new| {
                            old.symbol == new.symbol
                                && old.side == new.side
                                && (new.contracts != 0.0 || new.notional != 0.0)
                        })
                    })
                    .map(|old| (old.symbol.clone(), old.side))
                    .collect();
                cx.store.set_positions(rows);
                cx.store
                    .reconcile_positions_except(true, coverage.unproven());
                #[cfg(not(target_arch = "wasm32"))]
                if cx.store.positions_complete()
                    && let Some(at) = rest
                        .timestamp
                        .and_then(|timestamp| serde_json::from_str(timestamp.get()).ok())
                {
                    closed.extend(
                        self.account
                            .stop_side_closes
                            .iter()
                            .map(|(symbol, side, _)| (symbol.clone(), *side)),
                    );
                    closed.extend(self.account.stop_fills.iter().filter_map(|fill| {
                        let (symbol, side) = fill.scope()?;
                        Some((symbol.into(), guarded_side(side)))
                    }));
                    for (symbol, side) in closed {
                        self.record_stop_side_close(cx, symbol, side, at);
                    }
                    self.publish_stop_closures(cx);
                }
                if let Some(balance) = balance {
                    cx.store.set_balance(balance);
                }
                for s in cx
                    .store
                    .markets()
                    .iter()
                    .map(|m| m.symbol.clone())
                    .collect::<Vec<_>>()
                {
                    self.sync_setting(cx, &s);
                }
            }
            Request::Orders {
                algo,
                rows,
                proofs,
                invalid,
                revision,
                page,
                seen,
                page_count,
                stamps,
                coverage,
                empty_roots,
            } => {
                let i = algo as usize;
                if invalid || revision != self.account.order_revisions[i] {
                    self.account.inflight[2 + i] = false;
                    return;
                }
                let Ok(meta) = serde_json::from_str::<Page>(data) else {
                    self.account.inflight[2 + i] = false;
                    cx.notice(
                        Level::Error,
                        code::STREAM_MALFORMED,
                        "Orderly invalid order page",
                    );
                    return;
                };
                if meta.meta.as_ref().is_some_and(|m| {
                    m.current_page.is_some_and(|p| p != page)
                        || m.records_per_page.is_some_and(|n| n > 500)
                }) {
                    self.account.inflight[2 + i] = false;
                    cx.retried_failure("orderly.account:1195", "Orderly inconsistent pagination");
                    return;
                }
                let more = meta
                    .meta
                    .and_then(|m| m.total)
                    .map_or(page_count > 0, |total| (seen.len() as u64) < total);
                if more {
                    if page >= 50 || page_count == 0 {
                        self.account.inflight[2 + i] = false;
                        cx.retried_failure(
                            "orderly.account:1209",
                            "Orderly order pagination incomplete",
                        );
                        return;
                    }
                    self.account_read(
                        cx,
                        Request::Orders {
                            algo,
                            rows,
                            proofs,
                            invalid: false,
                            revision,
                            page: page + 1,
                            seen,
                            page_count: 0,
                            stamps,
                            coverage,
                            empty_roots,
                        },
                    );
                    return;
                }
                self.account.inflight[2 + i] = false;
                if stamps
                    .iter()
                    .any(|(id, new)| snapshot_older(self.account.order_stamps.get(id), *new))
                {
                    return;
                }
                self.account.loaded[i] = true;
                if algo {
                    self.account.algo_snapshots += 1;
                    self.account.empty_roots = empty_roots;
                } else {
                    for id in self.account.uncertain_placements.drain() {
                        cx.store.remove_orders(&[&id]);
                    }
                }
                let mut combined: Vec<_> = cx
                    .store
                    .orders()
                    .iter()
                    .filter(|o| {
                        o.parent_id.is_some() != algo
                            || o.status == OrderStatus::Creating
                            || ((!coverage.allows_absence(&o.id)
                                || o.parent_id
                                    .as_ref()
                                    .is_some_and(|p| !coverage.allows_absence(p)))
                                && !self.account.terminal.contains(&o.id)
                                && !o.parent_id.as_ref().is_some_and(|p| {
                                    self.account.terminal.contains(&format!("root:{p}"))
                                })
                                && !rows.iter().any(|row| row.id == o.id))
                    })
                    .cloned()
                    .collect();
                self.account
                    .proofs
                    .retain(|id, _| combined.iter().any(|o| &o.id == id));
                self.account.proofs.extend(proofs);
                for (id, new) in stamps {
                    merge_stamp(&mut self.account.order_stamps, id, new);
                }
                combined.extend(rows.into_iter().filter(|o| {
                    !self.account.terminal.contains(&o.id)
                        && !o
                            .parent_id
                            .as_ref()
                            .is_some_and(|p| self.account.terminal.contains(&format!("root:{p}")))
                }));
                if self.account.loaded.iter().all(|b| *b) {
                    let part = if algo { "algo" } else { "regular" };
                    cx.store
                        .set_orders_part(combined, Some((part, &["regular", "algo"])));
                } else {
                    for o in combined {
                        cx.store.upsert_order(o);
                    }
                }
            }
        }
    }
    pub(crate) fn account_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        error: &str,
    ) {
        cx.retried_failure("orderly.account:1297", error);
        match request {
            Request::Info => {
                if self.account.startup_retry.is_none() {
                    self.account.startup_retry = Some(cx.set_timer(5000.0));
                }
            }
            Request::Modes { .. } => {
                self.account_ready(cx);
                self.modes_answered(cx);
            }
            Request::Positions { .. } => self.account.inflight[1] = false,
            Request::Orders { algo, .. } => self.account.inflight[2 + algo as usize] = false,
        }
    }
    fn private_connect(&mut self, cx: &mut Cx<'_, Pending>) {
        self.account.authenticated = false;
        self.account.socket.open = false;
        self.account.socket.supervisor.connecting(cx);
        self.account.socket.socket = Some(
            cx.connect(
                safe_cex_engine::SocketSpec::new(self.private_url())
                    .channel(safe_cex_engine::SocketChannel::Private),
            ),
        );
    }
    pub(crate) fn private_open(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId) {
        if self.account.socket.socket != Some(socket) || self.account.socket.open {
            return;
        }
        self.account.authenticated = false;
        self.account.socket.open = true;
        self.account.socket.supervisor.opened(cx);
        let Some(primary) = self.options.identities.primary.clone() else {
            cx.close(socket);
            self.private_close(cx, socket);
            return;
        };
        let url = self.private_url();
        cx.send_signed(
            socket,
            ControlFrame::authentication(String::new()),
            Box::new(sign::WsAuth::new(primary, &url)),
        );
    }
    pub(crate) fn private_close(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId) {
        if self.account.socket.socket != Some(socket) {
            return;
        }
        self.account.authenticated = false;
        self.account.socket.socket = None;
        self.account.socket.open = false;
        self.account.socket.supervisor.retry(cx);
    }
    pub(crate) fn order_terminal(&self, id: &str) -> bool {
        self.account.terminal.contains(id)
    }
    pub(crate) fn root_terminal(&self, parent: &str) -> bool {
        self.account.terminal.contains(&format!("root:{parent}"))
    }
    pub(crate) fn terminal_order(&mut self, id: &str) {
        if self.account.terminal.insert(id.into()) {
            self.account.terminal_order.push_back(id.into());
        }
        if self.account.terminal_order.len() > 4096 {
            let id = self.account.terminal_order.pop_front().unwrap();
            self.account.terminal.remove(&id);
            self.account.order_stamps.remove(&id);
            self.account.totals.remove(&id);
        }
    }
    fn prepare_fill_economics(
        &self,
        r: &OrderRow<'_>,
        id: &str,
    ) -> Result<PreparedObservation, String> {
        let filled = r
            .total_executed_quantity
            .or(r.executed)
            .map_or(0.0, |n| n.0);
        self.account
            .totals
            .get(id)
            .copied()
            .unwrap_or_default()
            .prepare_observed_average(
                filled,
                r.executed_quantity.map(|n| n.0),
                r.average_executed_price.map(|n| n.0),
                r.executed_price.map(|n| n.0),
            )
            .map_err(|_| "Orderly invalid execution quantity or price".to_string())
    }

    fn prepare_fill(&self, r: &OrderRow<'_>, order: &Order) -> Result<PreparedFill, String> {
        let prepared = self.prepare_fill_economics(r, &order.id)?;
        let total = prepared.observation();
        let native_ids = Self::native_fill_ids(r, &order.id);
        let execution_id = native_ids
            .iter()
            .flatten()
            .next()
            .cloned()
            .unwrap_or_else(|| {
                let filled = r
                    .total_executed_quantity
                    .or(r.executed)
                    .map_or(0.0, |n| n.0);
                format!("cumulative:{}:{}", order.id, filled)
            });
        Ok(PreparedFill {
            total,
            execution_id,
            #[cfg(not(target_arch = "wasm32"))]
            native_ids,
            delivery: prepared.delivery().map(|delivery| Fill {
                id: None,
                order_id: order.id.clone(),
                symbol: order.symbol.clone(),
                side: order.side,
                price: delivery.price(),
                amount: delivery.amount(),
            }),
            limit: order.limit_price().filter(|_| r.executed_price.is_none()),
        })
    }

    fn native_fill_ids(row: &OrderRow<'_>, order: &str) -> [Option<String>; 2] {
        let key =
            |kind, id: &str| (!matches!(id, "" | "0")).then(|| format!("{kind}:{order}:{id}"));
        [key("trade", &row.trade_id.0), key("match", &row.match_id.0)]
    }

    fn commit_fill(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        order: &Order,
        prepared: PreparedFill,
        terminal_stop: bool,
    ) {
        if let Some(total) = prepared.total {
            self.account.totals.insert(order.id.clone(), total);
        }
        let event = prepared.execution_id;
        let duplicate = self.account.executions.contains(&event);
        let position_observed = terminal_stop && event.starts_with("cumulative:");
        #[cfg(not(target_arch = "wasm32"))]
        let position_observed = if terminal_stop {
            // This report can settle its child, and a newer settled child on its side retires it.
            let Some(stop) = self
                .account
                .stop_fills
                .iter_mut()
                .find(|stop| stop.leaf_id == order.id)
            else {
                return;
            };
            let native_match = stop.execution_ids.iter().flatten().any(|id| *id == event);
            let previously_delivered = !stop.deliveries.identities.is_empty();
            let already_delivered = duplicate || stop.deliveries.identities.contains(&event);
            // Only an unambiguous shared native reference links terminal deliveries for this child.
            let alias = stop.consistent
                && stop.deliveries.observe(
                    prepared.native_ids,
                    already_delivered || prepared.delivery.is_some(),
                );
            if alias || already_delivered || prepared.delivery.is_some() {
                stop.deliveries.identities.insert(event.clone());
            }
            if alias || already_delivered {
                self.remember_fill_identity(event);
                return;
            }
            position_observed || (native_match && !previously_delivered)
        } else {
            false
        };
        let Some(fill) = prepared.delivery else {
            return;
        };
        if duplicate {
            return;
        }
        self.remember_fill_identity(event);
        if !position_observed {
            self.account.positions_revision += 1;
        }
        cx.fill(cx.within_limit(fill, prepared.limit));
    }

    fn remember_fill_identity(&mut self, event: String) {
        if self.account.executions.insert(event.clone()) {
            self.account.execution_order.push_back(event);
            if self.account.execution_order.len() > 4096 {
                self.account
                    .executions
                    .remove(&self.account.execution_order.pop_front().unwrap());
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn terminal_stop_fill(
        &self,
        r: &OrderRow<'_>,
        known: Option<&Order>,
        cached: Option<&Order>,
        at: u64,
    ) -> Option<StopFill> {
        let loss_stop = match known {
            Some(order) => {
                order.kind == OrderType::StopLoss
                    && order.reduce_only
                    && matches!(r.algo_type.as_ref(), "" | "STOP_LOSS")
            }
            None => r.algo_type == "STOP_LOSS",
        };
        if !loss_stop || raw_order_status(r, true) != "FILLED" || r.reduce_only == Some(false) {
            return None;
        }
        let valid = |id: &str| !id.is_empty() && id != "0";
        let leaf = r.algo_order_id.0.as_str();
        let group = match r.root_algo_order_id.0.as_str() {
            id if valid(id) => id,
            _ => known?.parent_id.as_deref()?,
        };
        if !valid(leaf) || !valid(group) || leaf == group {
            return None;
        }
        let created = self.account.created_pairs.get(group);
        let symbol = if r.symbol.is_empty() {
            known
                .map(|order| order.symbol.clone())
                .or_else(|| created.map(|pair| pair.0.clone()))
        } else {
            Some(symbol(&r.symbol)?)
        };
        let side = if r.side.is_empty() {
            known
                .map(|order| order.side)
                .or_else(|| created.map(|pair| pair.1))
        } else {
            Some(side(&r.side).ok()?)
        };
        let size = (r.quantity > 0.0).then_some(r.quantity);
        let cumulative = r.total_executed_quantity.map(|value| value.0);
        let mut proof = StopFill {
            leaf_id: leaf.into(),
            execution_ids: Self::native_fill_ids(r, leaf),
            later_executions: Vec::new(),
            group_id: group.into(),
            symbol,
            side,
            at: NonZeroU64::new(at),
            size,
            cumulative,
            last: r.executed_quantity.map(|value| value.0),
            consistent: matches!(r.status.as_ref(), "" | "FILLED"),
            closed_at: None,
            deliveries: TerminalDeliveries::default(),
        };
        proof.consistent &=
            StopFill::merge_quantity(&mut proof.cumulative, r.executed.map(|value| value.0));
        for order in [known, cached].into_iter().flatten() {
            proof.consistent &= StopFill::merge_quantity(
                &mut proof.size,
                (order.amount > 0.0).then_some(order.amount),
            );
        }
        if let Some((symbol, side, _)) = created {
            proof.bind(symbol, *side);
        }
        if let Some(total) = proof.cumulative {
            proof.consistent &= cached.is_none_or(|order| order.filled <= total)
                && self
                    .account
                    .totals
                    .get(leaf)
                    .is_none_or(|cursor| cursor.quantity() <= total);
        }
        proof.consistent &= proof.quantities_agree();
        Some(proof)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn record_stop_fill(&mut self, cx: &mut Cx<'_, Pending>, fill: StopFill) {
        // A child can end only once. Its sparse terminal report can precede the native fill ID.
        if let Some(prior) = self
            .account
            .stop_fills
            .iter_mut()
            .find(|prior| prior.leaf_id == fill.leaf_id)
        {
            prior.merge(fill);
        } else {
            if !fill
                .execution_ids
                .iter()
                .flatten()
                .any(|id| self.account.executions.contains(id))
            {
                self.account.positions_revision += 1;
            }
            self.retire_stop_fills(cx, 1);
            self.account.stop_fills.push_back(fill);
        }
        self.publish_stop_closures(cx);
    }

    /// A terminal report for a child this account no longer tracks, which must not deliver.
    #[cfg(not(target_arch = "wasm32"))]
    fn stop_fill_unknown(&self, fill: &StopFill) -> bool {
        !self
            .account
            .stop_fills
            .iter()
            .any(|tracked| tracked.leaf_id == fill.leaf_id)
            && self
                .account
                .retired_stop_fills
                .unknown(&fill.leaf_id, fill.at)
    }

    /// The closure a child proves: consistent and dated before a dated close, with fresh orders
    /// showing no live leg of its group. It has settled once its fill was also delivered.
    #[cfg(not(target_arch = "wasm32"))]
    fn stop_closure(cx: &Cx<'_, Pending>, fill: &StopFill) -> Option<FilledStopGroup> {
        let loaded = cx.store.loaded();
        let (symbol, side) = fill.scope()?;
        (loaded.orders
            && !loaded.orders_stale
            && fill.consistent
            && fill
                .at
                .zip(fill.closed_at)
                .is_some_and(|(at, close_at)| close_at >= at)
            && !cx.store.orders().iter().any(|order| {
                !matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
                    && (order.id == fill.leaf_id
                        || order.parent_id.as_ref() == Some(&fill.group_id))
            }))
        .then(|| FilledStopGroup {
            group_id: fill.group_id.clone(),
            symbol: symbol.into(),
            side,
        })
    }

    /// Tracked children are bounded by live position sides and the stops still settling on them.
    /// A side keeps only its newest settled child. Capacity retires settled children first, then
    /// stalled ones and ones without a closure, then the oldest. A retired child leaves only a
    /// bounded tombstone and its side's latest closure.
    #[cfg(not(target_arch = "wasm32"))]
    fn retire_stop_fills(&mut self, cx: &Cx<'_, Pending>, incoming: usize) {
        const TRACKED_STOP_FILLS: usize = 256;
        let fills = std::mem::take(&mut self.account.stop_fills);
        let closures: Vec<_> = fills
            .iter()
            .map(|fill| Self::stop_closure(cx, fill))
            .collect();
        let delivered = |fill: &StopFill| !fill.deliveries.identities.is_empty();
        let mut keep = vec![true; fills.len()];
        let mut sides = Vec::new();
        for (index, closure) in closures.iter().enumerate().rev() {
            if let Some(closure) = closure
                && delivered(&fills[index])
            {
                let side = (&closure.symbol, closure.side);
                keep[index] = !sides.contains(&side);
                sides.push(side);
            }
        }
        let mut excess = (keep.iter().filter(|kept| **kept).count() + incoming)
            .saturating_sub(TRACKED_STOP_FILLS);
        let stalled = |fill: &StopFill| !fill.consistent || fill.at.is_none() || !delivered(fill);
        for pass in 0..4 {
            for (index, fill) in fills.iter().enumerate() {
                let closed = closures[index].is_some();
                let candidate = match pass {
                    0 => closed && delivered(fill),
                    1 => !closed && stalled(fill),
                    2 => !closed,
                    _ => true,
                };
                if excess > 0 && keep[index] && candidate {
                    keep[index] = false;
                    excess -= 1;
                }
            }
        }
        for ((fill, kept), closure) in fills.into_iter().zip(keep).zip(closures) {
            if kept {
                self.account.stop_fills.push_back(fill);
            } else {
                self.account
                    .retired_stop_fills
                    .retire(&fill, closure, cx.now);
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn bind_stop_fills(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        group: &str,
        symbol: &str,
        side: OrderSide,
    ) {
        for fill in self
            .account
            .stop_fills
            .iter_mut()
            .filter(|fill| fill.group_id == group)
        {
            fill.bind(symbol, side);
        }
        self.publish_stop_closures(cx);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn publish_stop_closures(&mut self, cx: &mut Cx<'_, Pending>) {
        let closes = &self.account.stop_side_closes;
        for fill in &mut self.account.stop_fills {
            // An undated fill cannot order itself against a close.
            let (true, Some((symbol, side)), Some(_)) = (fill.consistent, fill.scope(), fill.at)
            else {
                continue;
            };
            let observed_at = closes
                .iter()
                .find_map(|(closed_symbol, closed_side, close_at)| {
                    (closed_symbol == symbol && *closed_side == guarded_side(side))
                        .then_some(*close_at)
                });
            fill.closed_at = fill.closed_at.max(observed_at);
        }
        self.retire_stop_fills(cx, 0);
        self.account.retired_stop_fills.expire_closures(cx.now);
        let mut groups: VecDeque<_> = self
            .account
            .retired_stop_fills
            .closures
            .iter()
            .map(|(closure, _)| closure.clone())
            .collect();
        for fill in &self.account.stop_fills {
            let (Some((symbol, side)), Some(at)) = (fill.scope(), fill.at) else {
                continue;
            };
            let group = FilledStopGroup {
                group_id: fill.group_id.clone(),
                symbol: symbol.into(),
                side,
            };
            if fill.consistent
                && fill.closed_at.is_some_and(|close_at| close_at >= at)
                && !groups.contains(&group)
            {
                groups.push_back(group);
            }
        }
        cx.store.set_filled_stop_groups(groups);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn record_stop_side_close(
        &mut self,
        cx: &Cx<'_, Pending>,
        symbol: String,
        side: PositionSide,
        at: NonZeroU64,
    ) {
        if cx.store.positions().iter().any(|position| {
            position.symbol == symbol
                && position.side == side
                && (position.contracts != 0.0 || position.notional != 0.0)
        }) {
            return;
        }
        let closes = &mut self.account.stop_side_closes;
        if let Some((_, _, prior)) = closes
            .iter_mut()
            .find(|(previous, guarded, _)| *previous == symbol && *guarded == side)
        {
            *prior = (*prior).max(at);
        } else {
            if closes.len() == 256 {
                closes.pop_front();
            }
            closes.push_back((symbol, side, at));
        }
    }

    fn prepare_execution<'r, 'a>(
        &self,
        cx: &Cx<'_, Pending>,
        r: &'r OrderRow<'a>,
        algo: bool,
        ts: u64,
    ) -> Result<PreparedExecution<'r, 'a>, String> {
        validate_execution_numbers(r)?;
        if algo {
            if (r.algo_order_id.0.is_empty() || r.algo_order_id.0 == "0")
                && (r.root_algo_order_id.0.is_empty() || r.root_algo_order_id.0 == "0")
            {
                return Err("Orderly missing algo root identity".into());
            }
            self.validate_execution_identity(cx, r)?;
        }
        let mut root = None;
        if algo {
            let raw_status = if matches!(
                r.root_algo_status.as_ref(),
                "FILLED" | "CANCELLED" | "REJECTED"
            ) {
                r.root_algo_status.as_ref()
            } else if matches!(r.algo_type.as_ref(), "POSITIONAL_TP_SL" | "TP_SL")
                && !r.algo_order_id.0.is_empty()
                && (r.root_algo_order_id.0.is_empty()
                    || r.root_algo_order_id.0 == "0"
                    || r.algo_order_id.0 == r.root_algo_order_id.0)
            {
                if r.algo_status.is_empty() {
                    r.status.as_ref()
                } else {
                    r.algo_status.as_ref()
                }
            } else {
                ""
            };
            if let Ok(final_status @ (OrderStatus::Closed | OrderStatus::Canceled)) =
                status(raw_status)
            {
                let parent = if r.root_algo_order_id.0.is_empty() || r.root_algo_order_id.0 == "0" {
                    &r.algo_order_id.0
                } else {
                    &r.root_algo_order_id.0
                };
                if !parent.is_empty() && parent != "0" {
                    let key = format!("root:{parent}");
                    let timestamp = r.timestamp.unwrap_or(ts);
                    if stamp_newer(self.account.order_stamps.get(&key), r.seq, timestamp) {
                        root = Some((parent.clone(), final_status, r.seq, timestamp));
                    }
                }
            }
        }
        let sparse = algo
            && r.trigger_price.is_none()
            && r.child_orders.is_empty()
            && !matches!(r.algo_type.as_ref(), "POSITIONAL_TP_SL" | "TP_SL");
        let known = sparse.then(|| cx.store.order(&r.algo_order_id.0)).flatten();
        #[cfg(not(target_arch = "wasm32"))]
        let sparse_stop_fill = sparse
            .then(|| self.terminal_stop_fill(r, known, known, r.timestamp.unwrap_or(ts)))
            .flatten();
        #[cfg(not(target_arch = "wasm32"))]
        if sparse_stop_fill.is_some()
            && (r.executed_price.is_some()
                || (r.average_executed_price.is_some()
                    && r.total_executed_quantity.or(r.executed).is_some()))
        {
            self.prepare_fill_economics(r, &r.algo_order_id.0)?;
        }
        // A sparse terminal leaf/BRACKET-entry report may omit the trigger and
        // immutable economic fields. It finalizes only that known native ID;
        // absence of children/trigger never proves completion of its whole root.
        if let Some(order) = known
            && let Ok(final_status @ (OrderStatus::Closed | OrderStatus::Canceled)) =
                status(raw_order_status(r, true))
        {
            if (!r.root_algo_order_id.0.is_empty()
                && r.root_algo_order_id.0 != "0"
                && order.parent_id.as_ref() != Some(&r.root_algo_order_id.0))
                || (!r.symbol.is_empty()
                    && symbol(&r.symbol).as_deref() != Some(order.symbol.as_str()))
                || (!r.side.is_empty() && side(&r.side)? != order.side)
            {
                return Err("Orderly terminal child identity mismatch".into());
            }
            let timestamp = r.timestamp.unwrap_or(ts);
            if stamp_newer(self.account.order_stamps.get(&order.id), r.seq, timestamp) {
                let mut order = order.clone();
                let fill = if let Some(total) = r.total_executed_quantity.or(r.executed) {
                    order.filled = order.filled.max(total.0);
                    order.remaining = (order.amount - order.filled).max(0.0);
                    Some(self.prepare_fill(r, &order)?)
                } else {
                    None
                };
                order.status = final_status;
                order.last_update = cx.now;
                return Ok(PreparedExecution {
                    root,
                    #[cfg(not(target_arch = "wasm32"))]
                    sparse_stop_fill,
                    rows: PreparedRows::Sparse {
                        execution: Box::new(SparseExecution { order, fill }),
                        seq: r.seq,
                        timestamp,
                    },
                });
            }
            return Ok(PreparedExecution {
                root,
                #[cfg(not(target_arch = "wasm32"))]
                sparse_stop_fill,
                rows: PreparedRows::StaleSparse,
            });
        }
        #[cfg(not(target_arch = "wasm32"))]
        if sparse_stop_fill.is_some() {
            return Ok(PreparedExecution {
                root,
                rows: PreparedRows::SparseTerminalLeaf {
                    id: r.algo_order_id.0.clone(),
                    seq: r.seq,
                    timestamp: r.timestamp.unwrap_or(ts),
                },
                sparse_stop_fill,
            });
        }
        let mut unknown = vec![];
        let orders = self.orders(cx, r, algo, &mut unknown)?;
        if !unknown.is_empty() {
            return Err(
                "Orderly working order market unavailable; preserving previous orders".into(),
            );
        }
        let mut prepared = Vec::with_capacity(orders.len());
        for mapped in orders {
            let row = mapped.row;
            let fill = if matches!(
                if algo && !row.algo_status.is_empty() {
                    row.algo_status.as_ref()
                } else {
                    row.status.as_ref()
                },
                "PARTIAL_FILLED" | "PARTIALLY_FILLED" | "FILLED"
            ) {
                Some(self.prepare_fill(row, &mapped.order)?)
            } else {
                None
            };
            prepared.push((mapped, fill));
        }
        Ok(PreparedExecution {
            root,
            rows: PreparedRows::Mapped(prepared),
            #[cfg(not(target_arch = "wasm32"))]
            sparse_stop_fill,
        })
    }

    // Native sparse/root identity validation is pure. A root cascade may not run
    // before a supplied child identity, side or nested tree has been validated.
    fn validate_execution_identity(
        &self,
        cx: &Cx<'_, Pending>,
        r: &OrderRow<'_>,
    ) -> Result<(), String> {
        fn walk(
            cx: &Cx<'_, Pending>,
            r: &OrderRow<'_>,
            parent: Option<&str>,
            native: Option<&str>,
            depth: usize,
            nodes: &mut usize,
        ) -> Result<(), String> {
            *nodes += 1;
            if depth > 8 || *nodes > 1000 {
                return Err("Orderly algo tree exceeds depth or node limit".into());
            }
            let bound_parent = parent.or_else(|| {
                (!r.root_algo_order_id.0.is_empty() && r.root_algo_order_id.0 != "0")
                    .then_some(r.root_algo_order_id.0.as_str())
            });
            let parent = bound_parent.or_else(|| {
                (!r.algo_order_id.0.is_empty() && r.algo_order_id.0 != "0")
                    .then_some(r.algo_order_id.0.as_str())
            });
            if !r.root_algo_order_id.0.is_empty()
                && r.root_algo_order_id.0 != "0"
                && Some(r.root_algo_order_id.0.as_str()) != parent
            {
                return Err("Orderly conflicting algo root identity".into());
            }
            if !r.side.is_empty() {
                side(&r.side)?;
            }
            if !r.symbol.is_empty() {
                let unified = symbol(&r.symbol).ok_or("Orderly invalid algo symbol identity")?;
                if cx
                    .store
                    .orders()
                    .iter()
                    .any(|old| old.parent_id.as_deref() == parent && old.symbol != unified)
                {
                    return Err("Orderly algo symbol identity mismatch".into());
                }
            }
            let native = native.or((!r.symbol.is_empty()).then_some(r.symbol.as_ref()));
            if !r.symbol.is_empty() && Some(r.symbol.as_ref()) != native {
                return Err("Orderly algo symbol identity mismatch".into());
            }
            if let Some(old) = cx.store.orders().iter().find(|o| o.id == r.algo_order_id.0)
                && ((bound_parent.is_some() && old.parent_id.as_deref() != bound_parent)
                    || (!r.symbol.is_empty()
                        && symbol(&r.symbol).as_deref() != Some(old.symbol.as_str()))
                    || (!r.side.is_empty() && side(&r.side)? != old.side))
            {
                return Err("Orderly terminal child identity mismatch".into());
            }
            for child in &r.child_orders {
                walk(cx, child, parent, native, depth + 1, nodes)?;
            }
            Ok(())
        }
        walk(cx, r, None, None, 0, &mut 0)
    }

    fn commit_execution(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        prepared: PreparedExecution<'_, '_>,
        algo: bool,
        ts: u64,
    ) {
        #[cfg(not(target_arch = "wasm32"))]
        let terminal_stop = prepared.sparse_stop_fill.is_some();
        #[cfg(target_arch = "wasm32")]
        let terminal_stop = false;
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(fill) = prepared.sparse_stop_fill {
            if self.stop_fill_unknown(&fill) {
                return;
            }
            self.record_stop_fill(cx, fill);
        }
        if let Some((parent, final_status, seq, timestamp)) = prepared.root {
            let key = format!("root:{parent}");
            self.account
                .order_stamps
                .insert(key.clone(), (seq, timestamp));
            self.terminal_order(&key);
            self.account.order_revisions[1] += 1;
            let ids: Vec<_> = cx
                .store
                .orders()
                .iter()
                .filter(|o| o.parent_id.as_deref() == Some(parent.as_str()))
                .map(|o| o.id.clone())
                .collect();
            for id in ids {
                self.terminal_order(&id);
                cx.store.update_order(&id, |o| o.status = final_status);
            }
        }
        let rows = match prepared.rows {
            PreparedRows::StaleSparse => return,
            #[cfg(not(target_arch = "wasm32"))]
            PreparedRows::SparseTerminalLeaf { id, seq, timestamp } => {
                if stamp_newer(self.account.order_stamps.get(&id), seq, timestamp) {
                    self.account
                        .order_stamps
                        .insert(id.clone(), (seq, timestamp));
                    self.account.order_revisions[1] += 1;
                    self.terminal_order(&id);
                }
                return;
            }
            PreparedRows::Sparse {
                execution,
                seq,
                timestamp,
            } => {
                let SparseExecution { order, fill } = *execution;
                #[cfg(not(target_arch = "wasm32"))]
                if self.account.retired_stop_fills.children.contains(&order.id) {
                    return;
                }
                if let Some(fill) = fill {
                    self.commit_fill(cx, &order, fill, terminal_stop);
                }
                self.account
                    .order_stamps
                    .insert(order.id.clone(), (seq, timestamp));
                self.account.order_revisions[1] += 1;
                self.terminal_order(&order.id);
                self.account.proofs.remove(&order.id);
                cx.store.upsert_order(order);
                return;
            }
            PreparedRows::Mapped(rows) => rows,
        };
        for (mapped, fill) in rows {
            let order = mapped.order;
            #[cfg(not(target_arch = "wasm32"))]
            if algo && self.account.retired_stop_fills.children.contains(&order.id) {
                continue;
            }
            let timestamp = mapped.timestamp.unwrap_or(ts);
            if let Some(fill) = fill {
                #[cfg(target_arch = "wasm32")]
                let terminal_stop = false;
                #[cfg(not(target_arch = "wasm32"))]
                let terminal_stop = if algo
                    && let Some(proof) = self.terminal_stop_fill(
                        mapped.row,
                        Some(&order),
                        cx.store.order(&order.id),
                        timestamp,
                    ) {
                    if self.stop_fill_unknown(&proof) {
                        continue;
                    }
                    self.record_stop_fill(cx, proof);
                    true
                } else {
                    false
                };
                self.commit_fill(cx, &order, fill, terminal_stop);
            }
            if !stamp_newer(
                self.account.order_stamps.get(&order.id),
                mapped.seq,
                timestamp,
            ) || ((self.account.terminal.contains(&order.id)
                || order
                    .parent_id
                    .as_ref()
                    .is_some_and(|p| self.account.terminal.contains(&format!("root:{p}"))))
                && order.status == OrderStatus::Open)
            {
                continue;
            }
            self.account
                .order_stamps
                .insert(order.id.clone(), (mapped.seq, timestamp));
            self.account.order_revisions[algo as usize] += 1;
            if matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled) {
                self.terminal_order(&order.id);
            }
            self.account.proofs.insert(order.id.clone(), mapped.proof);
            cx.store.upsert_order(order);
        }
    }
    pub(crate) fn private_message(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        text: &str,
    ) -> Result<(), String> {
        #[derive(serde::Deserialize)]
        struct PositionTopic<'a> {
            topic: &'a str,
        }
        if self.account.authenticated
            && serde_json::from_str::<PositionTopic<'_>>(text)
                .is_ok_and(|event| event.topic == "position")
        {
            cx.store.invalidate_positions();
            self.account.positions_revision += 1;
        }
        let env: Envelope<'_> = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let socket = self.account.socket.socket.unwrap();
        self.account.socket.supervisor.received(cx.now);
        if env.event == "auth" {
            if env.success != Some(true) {
                cx.close(socket);
                self.private_close(cx, socket);
                cx.notice(
                    Level::Error,
                    code::AUTH_REJECTED,
                    format!("Orderly socket authentication rejected: {}", env.message),
                );
                return Ok(());
            }
            if !self.account.authenticated {
                self.account.authenticated = true;
                self.account.socket.supervisor.authenticated(cx);
                for topic in ["executionreport", "algoexecutionreportv2", "position"] {
                    #[derive(Serialize)]
                    struct Sub<'a> {
                        topic: &'a str,
                        event: &'a str,
                    }
                    cx.send(
                        socket,
                        ControlFrame::subscription(
                            serde_json::to_string(&Sub {
                                topic,
                                event: "subscribe",
                            })
                            .unwrap(),
                        ),
                    );
                }
                self.account.socket.ping_at = cx.now;
                cx.send(socket, ControlFrame::heartbeat("{\"event\":\"ping\"}"));
                self.account_poll(cx, true);
            }
            return Ok(());
        }
        if env.event == "ping" {
            cx.send(socket, ControlFrame::heartbeat("{\"event\":\"pong\"}"));
            return Ok(());
        }
        if env.event == "pong" {
            return Ok(());
        }
        if env.success == Some(false) {
            cx.close(socket);
            self.private_close(cx, socket);
            cx.notice(
                Level::Error,
                code::SUBSCRIPTION_REJECTED,
                format!("Orderly private subscription rejected: {}", env.message),
            );
            return Ok(());
        }
        if !self.account.authenticated {
            return Ok(());
        }
        let Some(data) = env.data else {
            return Ok(());
        };
        match env.topic.as_ref() {
            "executionreport" | "algoexecutionreportv2" => {
                let algo = env.topic == "algoexecutionreportv2";
                let rows: Vec<&serde_json::value::RawValue> = if data.get().starts_with('[') {
                    serde_json::from_str(data.get()).map_err(|e| e.to_string())?
                } else if data.get().starts_with('{') {
                    vec![data]
                } else {
                    return Err("Orderly execution container must be an object or array".into());
                };
                let mut admission = RowAdmission::<String>::default();
                for raw in rows {
                    let row: OrderRow<'_> = match serde_json::from_str(raw.get()) {
                        Ok(row) => row,
                        Err(error) => {
                            admission.skip(
                                cx,
                                order_key(raw.get(), algo),
                                Level::Warn,
                                format!("Orderly skipped execution row: {error}"),
                            );
                            continue;
                        }
                    };
                    let prepared = self.prepare_execution(cx, &row, algo, env.ts);
                    let message = prepared.as_ref().err().cloned().unwrap_or_default();
                    if let Some(prepared) = admission.admit(
                        cx,
                        prepared.map_err(|_| order_key(raw.get(), algo)),
                        Level::Warn,
                        message,
                    ) {
                        self.commit_execution(cx, prepared, algo, env.ts);
                    }
                }
            }
            "position" => {
                let push: PositionPush<'_> =
                    serde_json::from_str(data.get()).map_err(|e| e.to_string())?;
                let mut admission = RowAdmission::<String>::default();
                for raw in push.positions {
                    let r: PositionRow<'_> = match serde_json::from_str(raw.get()) {
                        Ok(row) => row,
                        Err(error) => {
                            admission.skip(
                                cx,
                                position_identity(raw.get()),
                                Level::Warn,
                                format!("Orderly skipped position row: {error}"),
                            );
                            continue;
                        }
                    };
                    let mapped = self.position(cx, &r);
                    let message = mapped.as_ref().err().cloned().unwrap_or_default();
                    if let Some(Some(p)) = admission.admit(
                        cx,
                        mapped.map_err(|_| position_identity(raw.get())),
                        Level::Warn,
                        message,
                    ) {
                        let ts = r.timestamp.unwrap_or(env.ts);
                        if stamp_newer(self.account.position_stamps.get(&p.id), r.seq, ts) {
                            #[cfg(not(target_arch = "wasm32"))]
                            let closed = if p.contracts == 0.0 && p.notional == 0.0 {
                                [Some(PositionSide::Long), Some(PositionSide::Short)]
                            } else {
                                let flipped = cx
                                    .store
                                    .position(&p.id)
                                    .and_then(|old| (p.side != old.side).then_some(old.side));
                                [flipped, None]
                            };
                            #[cfg(not(target_arch = "wasm32"))]
                            let symbol = p.symbol.clone();
                            self.account
                                .position_stamps
                                .insert(p.id.clone(), (r.seq, ts));
                            self.account.positions_revision += 1;
                            cx.store.upsert_position(p);
                            #[cfg(not(target_arch = "wasm32"))]
                            if let Some(at) = NonZeroU64::new(ts)
                                && closed.iter().any(Option::is_some)
                            {
                                for side in closed.into_iter().flatten() {
                                    self.record_stop_side_close(cx, symbol.clone(), side, at);
                                }
                                self.publish_stop_closures(cx);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
    pub(crate) fn account_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        if self.account.startup_retry == Some(timer) {
            self.account.startup_retry = None;
            self.account_read(cx, Request::Info);
            return true;
        }
        if self.account.tick == Some(timer) {
            self.account.tick = None;
            self.account.ticks = self.account.ticks.wrapping_add(1);
            self.account_poll(cx, self.account.ticks.is_multiple_of(4));
            self.account.tick =
                Some(cx.set_poll_timer_with_bounds(self.poll_interval(), POLL_FLOOR));
            return true;
        }
        match self.account.socket.supervisor.on_timer(cx, timer) {
            SocketTick::Unhandled => return false,
            SocketTick::Reconnect => self.private_connect(cx),
            SocketTick::Ping => {
                if let Some(socket) = self.account.socket.socket {
                    self.account.socket.ping_at = cx.now;
                    cx.send(socket, ControlFrame::heartbeat("{\"event\":\"ping\"}"));
                }
            }
            SocketTick::TimedOut(_) => {
                if let Some(socket) = self.account.socket.socket {
                    cx.close(socket);
                    self.private_close(cx, socket);
                }
            }
            SocketTick::Handled => {}
        }
        true
    }
}

impl Request {
    pub(crate) fn startup_sections(&self) -> safe_cex_engine::startup::Sections {
        use safe_cex_engine::startup::Sections as S;
        match self {
            Self::Info => S::BALANCE,
            Self::Positions { .. } => S::POSITIONS,
            Self::Orders { .. } => S::ORDERS,
            Self::Modes { .. } => S::POSITIONS,
        }
    }
}

#[cfg(test)]
mod security_poll_interval {
    use super::*;
    #[test]
    fn native_options_cannot_bypass_bounded_polling_or_pause_semantics() {
        for (value, expected) in [
            (0.001, 1000.0),
            (1e20, 120000.0),
            (f64::INFINITY, f64::INFINITY),
        ] {
            let venue = Orderly::new(crate::Options {
                tick_interval: Some(value),
                ..crate::Options::default()
            });
            assert_eq!(venue.poll_interval(), expected);
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/margin_mode_rows.rs"]
mod margin_mode_rows;
