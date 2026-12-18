//! Atomic private snapshots, protected from newer stream and command updates.
use super::*;
use safe_cex_engine::ControlFrame;
use safe_cex_engine::Level;
use safe_cex_engine::backoff::Backoff;
use safe_cex_engine::coverage::{RowReports, SnapshotBuilder};
use safe_cex_engine::credential_selection::{
    CredentialRole, CredentialUnavailable, PrimaryReason, SlotPolicy, Slots,
};
use safe_cex_engine::execution::{
    Arithmetic, CumulativePrice, Cursor, ExecutionRounding, Rejection, Report,
};
use safe_cex_engine::fresh_positions::FreshPositions;
use safe_cex_engine::log::code;
use safe_cex_engine::model::*;
use safe_cex_engine::selected_read::{
    AdmittedRead, BackgroundReadError, LocalRefusal, ReadPolicy, ReadRequest, ReadRole,
    SelectedRead,
};
use safe_cex_engine::startup::rate_limit_pause_ms;
use safe_cex_engine::{Fill, OrderSnapshotToken};
use serde::Deserialize;
use std::collections::{HashMap, HashSet, VecDeque};

mod venue_state;

/// BloFin counts REST limits per one-minute window, so a 418/429 without
/// `Retry-After` waits out a whole window before the settings read retries.
const RATE_LIMIT_PAUSE_MS: f64 = 60_000.0;

/// A skipped row is an error only when the store has no copy for it to keep.
fn skip_level(stored: bool) -> Level {
    if stored { Level::Warn } else { Level::Error }
}
/// Logs a skipped row once per `key` until it maps again; polls would otherwise repeat it.
fn log_skip(
    cx: &mut Cx<'_, Pending>,
    logged: &mut RowReports<String>,
    key: &str,
    level: Level,
    message: impl Into<String>,
) {
    logged.report(cx, key.to_owned(), level, message);
}
/// The identity fields of a position or order row that failed to decode.
/// The one read-cover scope of BloFin's account-wide pending-order census.
const ORDERS_SCOPE: &str = "orders";
/// The least wait before the census owed after one the stream outran, so a
/// busy symbol cannot drive back-to-back census reads.
const CENSUS_FOLLOW_UP_MS: f64 = 2_000.0;
/// BloFin cancels a reduce-only order with nothing to reduce seconds after accepting it.
const REDUCE_ONLY_NOTICE_WINDOW_MS: f64 = 5_000.0;

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RowIdentity<'a> {
    #[serde(borrow, default)]
    inst_id: Option<Str<'a>>,
    #[serde(borrow, default)]
    inst_type: Option<Str<'a>>,
    #[serde(borrow, default)]
    position_side: Option<Str<'a>>,
    #[serde(borrow, default)]
    order_id: Option<Str<'a>>,
    #[serde(borrow, default)]
    tpsl_id: Option<Str<'a>>,
    #[serde(borrow, default)]
    algo_id: Option<Str<'a>>,
}

#[derive(Clone, Default)]
pub struct Source {
    execution_baseline: (f64, Option<f64>),
    pub inst_id: String,
    pub margin_mode: String,
    pub position_side: String,
    pub order_id: String,
    linked_parent_caller: Option<Option<String>>,
    pub tpsl_id: String,
    pub algo_id: String,
    pub trigger_price_type: String,
    pub order_price: f64,
    pub tp: f64,
    pub sl: f64,
    pub tp_type: String,
    pub sl_type: String,
    pub tp_reference_seq: u64,
    pub sl_reference_seq: u64,
    pub tp_order_price: f64,
    pub sl_order_price: f64,
}
fn execution_key(symbol: &str, family: u8, id: &str, caller: Option<&str>) -> String {
    let caller = caller.unwrap_or_default();
    format!("{symbol}\0{family}\0{caller}\0{id}")
}

fn order_execution_key(order: &Order) -> String {
    execution_key(
        &order.symbol,
        terminal_family(order),
        &order.id,
        order.client_order_id.as_deref(),
    )
}

fn terminal_family(order: &Order) -> u8 {
    match order.kind {
        OrderType::Conditional => 2,
        OrderType::StopLoss | OrderType::TakeProfit if order.parent_id.is_none() => 1,
        _ => 0,
    }
}

impl Source {
    pub(crate) fn same_native_order(&self, prior: &Self) -> bool {
        self.inst_id == prior.inst_id
            && if !self.tpsl_id.is_empty() {
                self.tpsl_id == prior.tpsl_id
            } else if !self.algo_id.is_empty() {
                self.algo_id == prior.algo_id
            } else {
                self.order_id == prior.order_id
                    && prior.tpsl_id.is_empty()
                    && prior.algo_id.is_empty()
            }
    }

    /// Links the parent's caller once; an untagged link takes the parent's first caller.
    fn link_parent(&mut self, parent: Option<Option<String>>) {
        if self.linked_parent_caller.is_none()
            || (self.linked_parent_caller == Some(None)
                && parent.as_ref().is_some_and(Option::is_some))
        {
            self.linked_parent_caller = parent;
        }
    }

    /// Whether the parent now carries a caller other than the explicit linked one.
    fn linked_to_other_caller(linked: Option<&Option<String>>, parent: Option<&Order>) -> bool {
        match (linked.and_then(Option::as_ref), parent) {
            (Some(linked), Some(parent)) => parent.client_order_id.as_ref() != Some(linked),
            _ => false,
        }
    }

    fn observe_references(&mut self, previous: Option<&Self>, seq: u64) {
        let previous = previous.filter(|prior| self.same_native_order(prior));
        for (price, kind, revision, prior) in [
            (
                self.tp,
                &mut self.tp_type,
                &mut self.tp_reference_seq,
                previous.map(|p| (&p.tp_type, p.tp_reference_seq)),
            ),
            (
                self.sl,
                &mut self.sl_type,
                &mut self.sl_reference_seq,
                previous.map(|p| (&p.sl_type, p.sl_reference_seq)),
            ),
        ] {
            if !kind.is_empty() {
                if *revision == 0 {
                    *revision = seq;
                }
            } else if price > 0.0
                && let Some((known, known_seq)) = prior
            {
                kind.clone_from(known);
                *revision = known_seq;
            }
        }
    }

    fn clear_protection(&mut self, stop: bool) {
        if stop {
            self.sl = 0.0;
            self.sl_order_price = 0.0;
            self.sl_type.clear();
            self.sl_reference_seq = 0;
        } else {
            self.tp = 0.0;
            self.tp_order_price = 0.0;
            self.tp_type.clear();
            self.tp_reference_seq = 0;
        }
    }

    fn publish_references(&self, order: &mut Order) {
        let extra = order.extra.get_or_insert_with(OrderExtra::default);
        if order.kind != OrderType::StopLoss {
            extra.tp_trigger_type = Blofin::reported_trigger(&self.tp_type);
        }
        if order.kind != OrderType::TakeProfit {
            extra.sl_trigger_type = Blofin::reported_trigger(&self.sl_type);
        }
    }

    // Share the store-update instantiation across reconciliation and verification.
    #[inline(never)]
    pub(crate) fn publish_stored_references(&self, store: &mut safe_cex_engine::Store, id: &str) {
        if store.order(id).is_some_and(|order| {
            store
                .market(&order.symbol)
                .is_some_and(|market| market.id == self.inst_id)
        }) {
            store.update_order(id, |order| self.publish_references(order));
        }
    }

    pub(crate) fn absorb_newer_references(&mut self, parent: &Self) {
        if parent.tp_reference_seq > self.tp_reference_seq {
            self.tp_type.clone_from(&parent.tp_type);
            self.tp_reference_seq = parent.tp_reference_seq;
        }
        if parent.sl_reference_seq > self.sl_reference_seq {
            self.sl_type.clone_from(&parent.sl_type);
            self.sl_reference_seq = parent.sl_reference_seq;
        }
    }
}

// BloFin reports cumulative quantities/value, not individual execution IDs.
// Keep early observations until the first complete REST census proves a prefix.
struct Execution {
    key: String,
    caller: Option<String>,
    fill: Fill,
    qty: f64,
    value: f64,
    contract: f64,
    updated: f64,
    /// The algo or TP/SL ids a plain order names: what triggered it (AGT-196).
    /// UNVERIFIED: no live BloFin triggered-order sample confirms these ids.
    /// Native only: a page needs no claim.
    #[cfg(not(target_arch = "wasm32"))]
    triggered_by: [String; 2],
}

/// The (price, amount) a stored row shows before and after proven native edits,
/// held until a frame shows the latest (TEAL-216). BloFin frames carry no edit
/// sequence, so a frame still showing a superseded pair predates an edit and must
/// not move the row back; any other pair is a newer edit made elsewhere.
pub(crate) struct AmendFence {
    identity: String,
    superseded: Vec<(f64, f64)>,
    after: (f64, f64),
}
impl AmendFence {
    fn reads(order: &Order, (price, amount): (f64, f64)) -> bool {
        near(order.price, price) && near(order.amount, amount)
    }
    fn predates(&self, order: &Order) -> bool {
        self.identity == order_execution_key(order)
            && !self.holds(order)
            && self.superseded.iter().any(|&pair| Self::reads(order, pair))
    }
    fn holds(&self, order: &Order) -> bool {
        self.identity == order_execution_key(order) && Self::reads(order, self.after)
    }
}
impl Account {
    /// A proven edit moved `id` from `before` to `after`; an earlier unreconciled
    /// edit's pairs stay superseded too, so its frames remain stale.
    pub(crate) fn fence_amend(&mut self, order: &Order, after: (f64, f64)) {
        let before = (order.price, order.amount);
        let identity = order_execution_key(order);
        let fence = self
            .amend_fences
            .entry(order.id.clone())
            .or_insert_with(|| AmendFence {
                identity: identity.clone(),
                superseded: Vec::new(),
                after,
            });
        if fence.identity != identity {
            *fence = AmendFence {
                identity,
                superseded: Vec::new(),
                after,
            };
        }
        for pair in [fence.after, before] {
            let reads = |(p, a): (f64, f64)| near(p, pair.0) && near(a, pair.1);
            if !reads(after) && !fence.superseded.iter().any(|&known| reads(known)) {
                fence.superseded.push(pair);
            }
        }
        fence.after = after;
    }
}
pub(crate) fn near(got: f64, want: f64) -> bool {
    (got - want).abs() <= want.abs() * 1e-9 + 1e-12
}

#[derive(Clone, Copy)]
struct ExecutionPrefix {
    // Liveness does not imply that a cumulative quantity has been observed.
    baseline: Option<(f64, Option<f64>)>,
    // An accepted authenticated live order retains this provenance across
    // later clock corrections, independently of whether it has filled yet.
    live: bool,
}

#[derive(Default)]
pub(crate) struct Account {
    pub(super) authenticated: bool,
    pub connection: Connection,
    pub margin: Option<MarginType>,
    pub mode_loaded: bool,
    pub positions_revision: u64,
    pub balance_revision: u64,
    pub settings_revision: u64,
    orders_busy: bool,
    startup_started: bool,
    /// Admission bound for unproven orders; a live prefix owns its provenance.
    session_started: f64,
    session_started_at: f64,
    orders_seeded: bool,
    /// A reconcile snapshot was requested while another was in flight.
    reconcile_owed: bool,
    uncertainty_generation: u64,
    /// Symbols of this census's rejected rows that could be an uncertain write:
    /// no stored copy proves them older. Empty text: the row names no market.
    census_unproven: Vec<String>,
    /// The earliest release among the running census's pages and families,
    /// each its own read; its rows are that old.
    census_read: Option<safe_cex_engine::order_read_cover::OrderReadMark>,
    /// A page answered outside its read response: the census proves nothing.
    census_read_lost: bool,
    reporting_started: f64,
    reporting_started_at: f64,
    startup_executions: VecDeque<Execution>,
    account_busy: bool,
    /// Numbers every positions read, so `readPositions` can name one it may trust.
    positions_read: u32,
    pub(crate) fresh_positions: FreshPositions,
    fresh_positions_timer: Option<TimerId>,
    /// The typed cause of the read failure being delivered, for its waiters.
    pub(crate) read_error: Option<VenueError>,
    pub sources: HashMap<String, Source>,
    /// Proven native edits no frame has shown yet, by store id.
    pub(crate) amend_fences: HashMap<String, AmendFence>,
    /// Counts writes to `sources`; `source_written` holds each source's latest, so an
    /// attached-leg proof can tell whether its entry's source moved since planning.
    pub(crate) source_writes: u64,
    pub(crate) source_written: HashMap<String, u64>,
    fills: HashMap<String, ExecutionPrefix>,
    fill_order: VecDeque<String>,
    terminal: HashSet<(String, u8, String, Option<String>)>,
    terminal_order: VecDeque<(String, u8, String, Option<String>)>,
    tick: Option<TimerId>,
    debounce: Option<TimerId>,
    retry: Option<(TimerId, u32)>,
    auth_failures: u32,
    /// Backs off the settings reads that gate startup; transient failures never end it.
    startup: safe_cex_engine::startup::Backoff<StartupRead>,
    /// Consecutive 152409 answers per settings read, indexed by `StartupRead`.
    signature_rejections: [u8; 2],
    pub startup_rejected: bool,
    /// Instrument ids (empty when unidentified) whose skipped position row was already logged.
    position_skips: RowReports<String>,
    /// Order ids (empty when unidentified) whose skipped row was already logged.
    order_skips: RowReports<String>,
}
/// How soon `readPositions` tries again after a read a newer stream frame overrode.
const FRESH_POSITIONS_RETRY_MS: f64 = 500.0;
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum StartupRead {
    Margin,
    Mode,
}
impl Account {
    fn execution_baseline(&self, id: &str) -> Option<(f64, Option<f64>)> {
        self.fills.get(id).and_then(|prefix| prefix.baseline)
    }
    fn execution_is_live(&self, id: &str) -> bool {
        self.fills.get(id).is_some_and(|prefix| prefix.live)
    }
    fn observe_live_order(&mut self, id: &str) {
        if let Some(prefix) = self.fills.get_mut(id) {
            prefix.live = true;
        } else {
            self.store_execution_record(
                id,
                ExecutionPrefix {
                    baseline: None,
                    live: true,
                },
            );
        }
    }
    fn adopt_execution_caller(&mut self, previous: &Order, observed: &Order) {
        if previous.id != observed.id
            || previous.symbol != observed.symbol
            || terminal_family(previous) != terminal_family(observed)
            || previous.client_order_id.is_some()
            || observed.client_order_id.is_none()
            || matches!(previous.status, OrderStatus::Closed | OrderStatus::Canceled)
        {
            return;
        }
        let key = order_execution_key(observed);
        if self.fills.contains_key(&key) {
            return;
        }
        let untagged = order_execution_key(previous);
        if let Some(prefix) = self.fills.remove(&untagged) {
            self.fill_order.retain(|stored| *stored != untagged);
            self.store_execution_record(&key, prefix);
        }
    }

    fn execution_order_is_new(&self, cx: &Cx<'_, Pending>, created: f64, updated: f64) -> bool {
        let (session_started, _) = self.execution_marks(cx.now, cx.protocol_now());
        created > 0.0
            && (session_started..=cx.protocol_now()).contains(&created)
            && (updated == 0.0 || created <= updated)
    }
    fn execution_marks(&self, now: f64, utc: f64) -> (f64, f64) {
        // Derive boundaries from immutable captures: a temporary rollback must
        // not persist after UTC recovers. Cap at the captured UTC so a suspended
        // scheduling clock cannot advance the fences past accumulated live fills.
        (
            self.session_started
                .min(utc - (now - self.session_started_at)),
            self.reporting_started
                .min(utc - (now - self.reporting_started_at)),
        )
    }
    fn execution_progress(&mut self, id: &str, qty: f64, value: Option<f64>) {
        if !matches!(
            execution_prefix(self.execution_baseline(id), qty, value),
            Ok(true)
        ) {
            return;
        }
        self.store_execution_prefix(id, qty, value);
    }
    fn historical_execution_floor(&mut self, id: &str, qty: f64) {
        if qty.is_finite() && qty > self.execution_baseline(id).map_or(0.0, |prefix| prefix.0) {
            // Unpriceable pre-session quantity is history, never a live suffix.
            self.store_execution_prefix(id, qty, None);
        }
    }
    fn store_execution_prefix(&mut self, id: &str, qty: f64, value: Option<f64>) {
        let live = self.execution_is_live(id);
        self.store_execution_record(
            id,
            ExecutionPrefix {
                baseline: Some((qty, value)),
                live,
            },
        );
    }
    fn store_execution_record(&mut self, id: &str, prefix: ExecutionPrefix) {
        self.fills.insert(id.to_owned(), prefix);
        self.fill_order.retain(|key| key != id);
        self.fill_order.push_back(id.to_owned());
        while self.fill_order.len() > 500 {
            if let Some(id) = self.fill_order.pop_front() {
                self.fills.remove(&id);
            }
        }
    }
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn terminal_contains(&self, instrument: &str, family: u8, id: &str) -> bool {
        self.terminal
            .contains(&(instrument.to_owned(), family, id.to_owned(), None))
    }

    fn remember_terminal(&mut self, instrument: &str, family: u8, id: &str) {
        self.remember_canceled_identity(instrument, family, id, None);
    }

    pub(crate) fn remember_canceled_identity(
        &mut self,
        instrument: &str,
        family: u8,
        id: &str,
        caller: Option<&str>,
    ) {
        let key = (
            instrument.to_owned(),
            family,
            id.to_owned(),
            caller.map(str::to_owned),
        );
        if self.terminal.insert(key.clone()) {
            self.terminal_order.push_back(key);
            if self.terminal_order.len() > 500
                && let Some(expired) = self.terminal_order.pop_front()
            {
                self.terminal.remove(&expired);
            }
        }
    }
}
/// One command-owned leverage Read under its selected opaque identity.
pub struct Leverage {
    read: AdmittedRead,
    symbol: String,
    inst_id: String,
    margin: MarginType,
    settings_revision: u64,
    positions_revision: u64,
}
pub enum Request {
    Margin {
        revision: u64,
    },
    Mode {
        revision: u64,
    },
    Positions {
        positions: SnapshotBuilder<String, Position>,
        used: f64,
        upnl: f64,
        positions_revision: u64,
        balance_revision: u64,
        failed: bool,
        read: u32,
        /// Owned rows on a market the catalogue does not list.
        unlisted: Vec<String>,
    },
    Balance {
        positions: SnapshotBuilder<String, Position>,
        used: f64,
        upnl: f64,
        wallet: f64,
        positions_revision: u64,
        balance_revision: u64,
        failed: bool,
        read: u32,
        unlisted: Vec<String>,
    },
    Orders {
        family: u8,
        page: u32,
        attempt: u32,
        cursor: String,
        last_cursor: String,
        page_rows: usize,
        rows: SnapshotBuilder<String, Order>,
        sources: HashMap<String, Source>,
        snapshot: OrderSnapshotToken,
        /// A Primary-signed reconcile snapshot: only it may clear an order fence.
        reconcile: bool,
        uncertainty_generation: u64,
        read_epoch: u64,
        failed: bool,
    },
}
impl Request {
    fn reconciles(&self) -> bool {
        matches!(
            self,
            Self::Orders {
                reconcile: true,
                ..
            }
        )
    }
}
impl Blofin {
    fn seed_execution_prefix(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        qty: f64,
        value: Option<f64>,
    ) {
        let display = id.rsplit('\0').next().unwrap_or(id);
        match execution_prefix(self.account.execution_baseline(id), qty, value) {
            Ok(true) => self.account.execution_progress(id, qty, value),
            Ok(false) => {}
            Err(error) => cx.notice(Level::Error, code::VALUATION_UNAVAILABLE, format!("BloFin execution price unavailable for order {display}: {error}; retained proven execution baseline")),
        }
    }
    /// The signed-GET selection every private read shares, with its native
    /// refusal text. A configured Secondary serves GETs beside a Primary; the
    /// refusal inspects the same immutable Slots that SelectedRead selects from.
    pub(crate) fn read_selection(
        &self,
    ) -> (Result<SelectedRead, CredentialUnavailable>, &'static str) {
        self.read_selection_for(ReadRole::Read { scope: None })
    }
    fn read_selection_for(
        &self,
        role: ReadRole,
    ) -> (Result<SelectedRead, CredentialUnavailable>, &'static str) {
        let slots = self.credential_slots();
        let credential = match role {
            ReadRole::Read { scope } => CredentialRole::Read { scope },
            ReadRole::Primary { reason, scope } => CredentialRole::PrimaryRead { reason, scope },
        };
        let refusal = match slots.select(credential) {
            Ok((_, identity)) if identity.passphrase.is_some() => None,
            Ok(_) => Some("BloFin requires a passphrase"),
            Err(_) => Some("BloFin requires API credentials"),
        };
        let selected = match refusal {
            Some(_) => Err(CredentialUnavailable::Missing),
            None => SelectedRead::select(&slots, role),
        };
        (
            selected,
            refusal.unwrap_or("BloFin requires API credentials"),
        )
    }
    fn credential_slots(&self) -> Slots<safe_cex_engine::signing::Identity> {
        let identities = &self.options.identities;
        Slots::new(
            identities
                .primary
                .clone()
                .filter(|_| !self.options.public_data_only),
            identities.secondary.clone(),
            SlotPolicy {
                secondary_requires_primary: true,
            },
        )
    }
    /// The trading job's credential for `role`: Primary for writes, and for
    /// the Verify GET the same Secondary-else-Primary selection reads use.
    pub(crate) fn trade_identity(
        &self,
        role: CredentialRole,
    ) -> Option<(
        safe_cex_engine::request_context::Credential,
        safe_cex_engine::signing::Identity,
    )> {
        let slots = self.credential_slots();
        let (selection, identity) = slots.select(role).ok()?;
        Some((
            selection.credential(identity.credential.clone()),
            identity.clone(),
        ))
    }
    pub(crate) fn fetch_leverage(&mut self, cx: &mut Cx<'_, Pending>, symbol: String) {
        let Some(market) = cx.store.market(&symbol) else {
            let Ok(context) = cx.admit_http_command(Self::read_policy()) else {
                return;
            };
            let _ = cx.fail_context(&context, format!("Unknown market {symbol}"));
            return;
        };
        let Some(margin) = self.account.margin.filter(|_| self.account.mode_loaded) else {
            let Ok(context) = cx.admit_http_command(Self::read_policy()) else {
                return;
            };
            let _ = cx.fail_context(&context, "BloFin margin mode is not loaded");
            return;
        };
        let inst_id = market.id.clone();
        let path = format!(
            "/api/v1/account/batch-leverage-info?instId={inst_id}&marginMode={}",
            if margin == MarginType::Isolated {
                "isolated"
            } else {
                "cross"
            }
        );
        let (selected, message) = self.read_selection();
        let Ok(read) = SelectedRead::command(
            cx,
            selected,
            ReadPolicy {
                timeout_ms: 20_000,
                pacing: None,
                retry: RetryPolicy::Never,
            },
            LocalRefusal {
                diagnostic: Some(message.into()),
                error: message.into(),
            },
        ) else {
            return;
        };
        let testnet = self.options.testnet;
        let leverage = |read| {
            Pending::Leverage(Leverage {
                read,
                symbol,
                inst_id,
                margin,
                settings_revision: self.account.settings_revision,
                positions_revision: self.account.positions_revision,
            })
        };
        if let Err((pending, error)) = read.queue(
            cx,
            ReadRequest {
                method: Method::Get,
                url: format!("{}{path}", self.host()),
                body: None,
                stream: None,
            },
            |identity| {
                Box::new(crate::dispatch_signing::Http::new(
                    identity.clone(),
                    testnet,
                    Method::Get,
                    path.clone(),
                    None,
                ))
            },
            leverage,
        ) {
            <Self as Venue>::on_sign_error(self, cx, pending, error.venue_error());
        }
    }
    /// Native terminal text, now bound to the command's own Read context.
    pub(crate) fn leverage_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        leverage: Leverage,
        error: VenueError,
    ) {
        let context = leverage.read.context();
        if cx.command_error_context(context, &error.message).is_ok() {
            let _ = cx.fail_context(context, error);
        }
    }
    pub(crate) fn leverage_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        leverage: Leverage,
        response: Response<'_>,
    ) {
        let context = leverage.read.context();
        if cx.validate_read_http_delivery(context, context).is_err() {
            return;
        }
        if let Err(e) = check(&response) {
            if response.body.contains("152401") || response.body.contains("152406") {
                self.account.auth_failures += 1;
            }
            self.leverage_failed(cx, leverage, VenueError::new(e));
            return;
        }
        self.account.auth_failures = 0;
        let Leverage {
            read,
            symbol,
            inst_id,
            margin,
            settings_revision,
            positions_revision,
        } = leverage;
        let result = (|| {
            let Data { data: rows } =
                serde_json::from_str::<Data<Vec<LeverageRow<'_>>>>(response.body)
                    .map_err(|_| "Malformed BloFin leverage response")?;
            if rows.is_empty() || rows.len() > 2 {
                return Err("Malformed BloFin leverage rows");
            }
            let expected_margin = if margin == MarginType::Isolated {
                "isolated"
            } else {
                "cross"
            };
            let mut sides = std::collections::HashSet::new();
            for row in &rows {
                if row.inst_id != inst_id
                    || row.margin_mode != expected_margin
                    || !matches!(row.position_side.as_ref(), "net" | "long" | "short")
                    || !row.leverage.0.is_finite()
                    || row.leverage.0 <= 0.0
                    || !sides.insert(row.position_side.as_ref())
                {
                    return Err("Malformed BloFin leverage row");
                }
            }
            let net = rows.iter().find(|row| row.position_side == "net");
            if net.is_some() && rows.len() != 1 {
                return Err("Conflicting BloFin leverage sides");
            }
            if settings_revision != self.account.settings_revision
                || positions_revision != self.account.positions_revision
            {
                return Err("BloFin leverage response was superseded");
            }
            let buy = rows
                .iter()
                .find(|row| row.position_side == "long")
                .or(net)
                .unwrap_or(&rows[0]);
            let sell = rows
                .iter()
                .find(|row| row.position_side == "short")
                .or(net)
                .unwrap_or(&rows[0]);
            #[derive(Serialize)]
            #[serde(rename_all = "camelCase")]
            struct FetchedLeverage {
                buy_leverage: f64,
                sell_leverage: f64,
                margin_type: MarginType,
                position_mode: PositionMode,
            }
            let result = FetchedLeverage {
                buy_leverage: buy.leverage.0,
                sell_leverage: sell.leverage.0,
                margin_type: margin,
                position_mode: if net.is_some() {
                    PositionMode::Oneway
                } else {
                    PositionMode::Hedged
                },
            };
            let json =
                serde_json::to_string(&result).map_err(|_| "Invalid BloFin leverage result")?;
            self.account.settings_revision += 1;
            self.account.positions_revision += 1;
            cx.store.update_setting(&symbol, |setting| {
                setting.leverage = result.buy_leverage;
                setting.buy_leverage = Some(result.buy_leverage);
                setting.sell_leverage = Some(result.sell_leverage);
                setting.margin_type = Some(margin);
            });
            Ok(json)
        })();
        match result {
            Ok(data) => {
                let _ = cx.done_context(read.context(), data);
            }
            Err(error) => {
                let _ = cx.fail_context(read.context(), error);
            }
        }
    }
    pub(crate) fn remember_terminal(&mut self, instrument: &str, family: u8, id: &str) {
        self.account.remember_terminal(instrument, family, id);
    }

    fn order_terminal(&self, store: &safe_cex_engine::Store, order: &Order) -> bool {
        store.market(&order.symbol).is_some_and(|market| {
            let family = terminal_family(order);
            self.account
                .terminal_contains(&market.id, family, &order.id)
                || match &order.client_order_id {
                    Some(client) => self.account.terminal.contains(&(
                        market.id.clone(),
                        family,
                        order.id.clone(),
                        Some(client.clone()),
                    )),
                    None => self.account.terminal.iter().any(|(inst, kind, id, _)| {
                        *inst == market.id && *kind == family && *id == order.id
                    }),
                }
        })
    }
    pub(crate) fn filled_native(
        &self,
        symbol: &str,
        family: u8,
        id: &str,
        caller: Option<&str>,
    ) -> f64 {
        self.account
            .execution_baseline(&execution_key(symbol, family, id, caller))
            .map_or(0.0, |value| value.0)
    }
    pub(crate) fn signed(&self) -> bool {
        !self.options.public_data_only && self.options.identities.primary.is_some()
    }
    /// One Background read per account leg, signed by the #2084 recipe; the
    /// native revision checks stay the join. A refused selection, admission or
    /// queue settles the leg through `account_failed` before any send.
    fn private_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        path: &str,
        request: Request,
        stream: bool,
    ) {
        // The snapshot that may clear an order fence reads as the trading account.
        let role = if request.reconciles() {
            ReadRole::Primary {
                reason: PrimaryReason::PostUnknownOrderRead,
                scope: None,
            }
        } else {
            ReadRole::Read { scope: None }
        };
        let (selected, message) = self.read_selection_for(role);
        let read = match SelectedRead::background(
            cx,
            selected,
            ReadPolicy {
                timeout_ms: 20_000,
                pacing: None,
                retry: RetryPolicy::Never,
            },
        ) {
            Ok(read) => read,
            Err(BackgroundReadError::Selection(_)) => {
                return self.account_failed(cx, request, message);
            }
            Err(BackgroundReadError::Admission(error)) => {
                let error = error.read_venue_error().message;
                return self.account_failed(cx, request, &error);
            }
        };
        let testnet = self.options.testnet;
        let path = path.to_owned();
        if let Err((Pending::Account(_, request), error)) = read.queue(
            cx,
            ReadRequest {
                method: Method::Get,
                url: format!("{}{path}", self.host()),
                body: None,
                stream: stream.then_some(ArrayAt::EnvelopeField("data")),
            },
            |identity| {
                Box::new(crate::dispatch_signing::Http::new(
                    identity.clone(),
                    testnet,
                    Method::Get,
                    path,
                    None,
                ))
            },
            |read| Pending::Account(read, request),
        ) {
            let error = error.read_venue_error().message;
            self.account_failed(cx, request, &error);
        }
    }
    pub(crate) fn private_start(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.signed() {
            return;
        }
        self.account.session_started = cx.protocol_now();
        self.account.session_started_at = cx.now;
        if let Err(error) = self.connect_feed(cx, true) {
            Self::socket_notice(cx, error);
        }
        self.account.tick = Some(cx.set_poll_timer(10_000.0));
        self.read_setting(cx, StartupRead::Margin);
        self.read_setting(cx, StartupRead::Mode);
    }
    pub(crate) fn read_setting(&mut self, cx: &mut Cx<'_, Pending>, read: StartupRead) {
        let revision = self.account.settings_revision;
        let (path, request) = match read {
            StartupRead::Margin => ("/api/v1/account/margin-mode", Request::Margin { revision }),
            StartupRead::Mode => ("/api/v1/account/position-mode", Request::Mode { revision }),
        };
        self.private_read(cx, path, request, false);
    }
    fn setting_loaded(&self, read: StartupRead) -> bool {
        match read {
            StartupRead::Margin => self.account.margin.is_some(),
            StartupRead::Mode => self.account.mode_loaded,
        }
    }
    /// Any outcome but 152409 ends that read's run of signature rejections.
    fn setting_unsettled(&mut self, cx: &mut Cx<'_, Pending>, read: StartupRead) {
        self.account.signature_rejections[read as usize] = 0;
        self.setting_retry(cx, read, 0.0);
    }
    /// An unloaded setting retries with backoff, never before `pause_ms`; the
    /// startup gate never fails closed.
    fn setting_retry(&mut self, cx: &mut Cx<'_, Pending>, read: StartupRead, pause_ms: f64) {
        if self.setting_loaded(read) {
            self.account.startup.succeeded(cx, &read);
        } else if !self.account.startup_rejected {
            self.account.startup.failed_after(cx, read, pause_ms);
        }
    }
    /// A refused key can never pass the settings reads, so startup fails instead
    /// of polling. Only documented key codes count; 152409 only when the same read
    /// gets it twice in a row, i.e. after one re-signed resend.
    fn settings_rejected(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: StartupRead,
        body: &str,
    ) -> bool {
        let envelope = serde_json::from_str::<Envelope<'_>>(body).ok();
        let rejections = &mut self.account.signature_rejections[read as usize];
        let Some(envelope) = envelope else {
            *rejections = 0;
            return false;
        };
        if envelope.code == "152409" {
            *rejections += 1;
            if *rejections < 2 {
                return false;
            }
        } else {
            *rejections = 0;
        }
        let Some(kind) = key_rejection(&envelope.code) else {
            return false;
        };
        let read_key = self.options.identities.secondary.is_some();
        let which = if read_key {
            "read-only API key"
        } else {
            "API key"
        };
        let error = rejection(which, &envelope.code, &envelope.msg, kind);
        self.reject_startup(cx, error, kind == ErrorKind::AuthInvalid && !read_key);
        true
    }
    /// Fails startup once and retires every private retry, read or socket.
    fn reject_startup(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        error: VenueError,
        trading_key_refused: bool,
    ) {
        if std::mem::replace(&mut self.account.startup_rejected, true) {
            return;
        }
        self.account.fresh_positions.failed(cx, 0, u32::MAX, &error);
        for read in [StartupRead::Margin, StartupRead::Mode] {
            self.account.startup.succeeded(cx, &read);
        }
        if let Some(timer) = self.account.tick.take() {
            cx.clear_timer(timer);
        }
        if let Some((timer, _)) = self.account.retry.take() {
            cx.clear_timer(timer);
        }
        if let Some(feed) = self.account.connection.feed {
            cx.stop_socket_feed(feed);
        }
        self.account.authenticated = false;
        if let Some(socket) = self.account.connection.socket.take() {
            cx.close(socket);
        }
        cx.notice(
            Level::Error,
            code::for_startup_error(&error),
            &error.message,
        );
        cx.startup_failed(error);
        // As Bybit: a refused trading key also stops the host's login loop.
        if trading_key_refused {
            cx.deactivate();
        }
    }
    fn private_url(&self) -> &'static str {
        if self.options.testnet {
            "wss://demo-trading-openapi.blofin.com/ws/private"
        } else {
            "wss://openapi.blofin.com/ws/private"
        }
    }
    /// The login signs through the provider with the Primary, as every
    /// private request does; a refusal latches the role and the engine closes.
    pub(crate) fn private_open(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId) {
        let Some(primary) = self.options.identities.primary.clone() else {
            cx.close(socket);
            if let Some(feed) = self.account.connection.feed {
                cx.stop_socket_feed(feed);
            }
            return;
        };
        cx.send_signed(
            socket,
            ControlFrame::authentication(String::new()),
            Box::new(crate::dispatch_signing::WsLogin::new(
                primary,
                self.private_url(),
            )),
        );

        cx.send(socket, ControlFrame::heartbeat("ping"));
    }
    pub(super) fn private_ready(&mut self, cx: &mut Cx<'_, Pending>) {
        self.account.authenticated = true;
        if self.account.margin.is_some() && self.account.mode_loaded {
            self.refresh_account(cx);
            self.refresh_orders(cx, 1);
        }
    }
    pub(super) fn private_auth_failure(&mut self, cx: &mut Cx<'_, Pending>, error: VenueError) {
        if !self.account.authenticated
            && !(cx.store.loaded().balance && cx.store.loaded().orders)
            && error.venue_code.as_deref() != Some("152409")
            && let Some(kind) = error.venue_code.as_deref().and_then(key_rejection)
        {
            let error = rejection(
                "API key login",
                error.venue_code.as_deref().unwrap_or_default(),
                error.venue_message.as_deref().unwrap_or_default(),
                kind,
            );
            self.reject_startup(cx, error, kind == ErrorKind::AuthInvalid);
            return;
        }
        cx.notice(Level::Error, code::STREAM_UNAVAILABLE, error.message);
    }
    pub(crate) fn refresh_account(&mut self, cx: &mut Cx<'_, Pending>) {
        // Frame-fed: positions and balance arrive as frames.
        if cx.frame_fed() || self.account.account_busy || !self.signed() {
            return;
        }
        self.account.account_busy = true;
        self.account.positions_read += 1;
        self.private_read(
            cx,
            "/api/v1/account/positions",
            Request::Positions {
                positions: SnapshotBuilder::default(),
                used: 0.0,
                upnl: 0.0,
                positions_revision: self.account.positions_revision,
                balance_revision: self.account.balance_revision,
                failed: false,
                read: self.account.positions_read,
                unlisted: Vec::new(),
            },
            true,
        );
    }
    /// `readPositions`: wait on the next read. One already out may predate the
    /// close, so it is followed by a new read and never answers.
    pub(crate) fn read_positions(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.signed()
            || self.account.margin.is_none()
            || !self.account.mode_loaded
            || self.account.startup_rejected
        {
            let error =
                VenueError::new("BloFin account is not loaded").kind(ErrorKind::InvalidInput);
            safe_cex_engine::fresh_positions::refuse(cx, error);
            return;
        }
        let need = self.account.positions_read + 1;
        if self.account.fresh_positions.admit(cx, vec![(0, need)]) {
            self.refresh_account(cx);
        }
    }
    /// At once for a waiter the read predates, else once a newer stream frame
    /// that held the read can have been overtaken.
    fn read_fresh_positions_again(&mut self, cx: &mut Cx<'_, Pending>, read: u32) {
        if self.account.fresh_positions.predates(0, read) {
            self.refresh_account(cx);
        } else if self.account.fresh_positions.owed(0)
            && self.account.fresh_positions_timer.is_none()
        {
            self.account.fresh_positions_timer = Some(cx.set_timer(FRESH_POSITIONS_RETRY_MS));
        }
    }
    pub(crate) fn reconcile_uncertain_orders(&mut self, cx: &mut Cx<'_, Pending>) {
        if !cx.reconcile_reask() {
            self.account.uncertainty_generation =
                self.account.uncertainty_generation.wrapping_add(1);
        }
        self.settle_retired_trade(cx);
        self.reconcile_orders(cx);
    }
    /// A Primary order snapshot that may clear an order fence; owed when
    /// another snapshot is in flight.
    pub(crate) fn reconcile_orders(&mut self, cx: &mut Cx<'_, Pending>) {
        if cx.reconcile_reask() && (self.account.orders_busy || self.account.retry.is_some()) {
            return;
        }
        self.account.reconcile_owed = true;
        self.refresh_orders(cx, 1);
    }
    pub(crate) fn refresh_orders(&mut self, cx: &mut Cx<'_, Pending>, attempt: u32) {
        // Frame-fed: the data source's ORDERS frames are the reconcile.
        if cx.frame_fed() || self.account.orders_busy || !self.signed() {
            return;
        }
        let Some(snapshot) = cx.store.begin_orders_snapshot() else {
            cx.notice(
                Level::Warn,
                code::SNAPSHOT_DISCARDED,
                "BloFin order snapshot fence exhausted",
            );
            return;
        };
        self.account.orders_busy = true;
        self.account.census_unproven.clear();
        self.account.census_read = None;
        self.account.census_read_lost = false;
        let reconcile = std::mem::take(&mut self.account.reconcile_owed);
        self.orders_page(
            cx,
            Request::Orders {
                family: 0,
                page: 0,
                attempt,
                cursor: String::new(),
                last_cursor: String::new(),
                page_rows: 0,
                rows: SnapshotBuilder::default(),
                sources: HashMap::new(),
                snapshot,
                reconcile,
                uncertainty_generation: self.account.uncertainty_generation,
                read_epoch: cx.order_read_epoch(),
                failed: false,
            },
        );
    }
    fn orders_page(&mut self, cx: &mut Cx<'_, Pending>, request: Request) {
        let Request::Orders { family, cursor, .. } = &request else {
            return;
        };
        let endpoint = match family {
            0 => "orders-pending",
            1 => "orders-tpsl-pending",
            _ => "orders-algo-pending",
        };
        let mut path = format!("/api/v1/trade/{endpoint}?limit=100");
        if *family == 2 {
            path.push_str("&orderType=trigger");
        }
        if !cursor.is_empty() {
            path.push_str("&after=");
            path.push_str(cursor);
        }
        self.private_read(cx, &path, request, true);
    }
    pub(crate) fn reported_trigger(value: &str) -> Option<StopTriggerType> {
        match value {
            "last" => Some(StopTriggerType::LastPrice),
            "mark" => Some(StopTriggerType::MarkPrice),
            "index" => Some(StopTriggerType::IndexPrice),
            _ => None,
        }
    }

    #[inline(never)]
    fn map_orders(&self, cx: &Cx<'_, Pending>, o: &OrderRow<'_>) -> Vec<Order> {
        if !o.inst_type.is_empty() && !o.inst_type.eq_ignore_ascii_case("SWAP") {
            return vec![];
        }
        let Some(m) = cx.store.market_by_id(&o.inst_id) else {
            return vec![];
        };
        let side = if o.side == "sell" {
            OrderSide::Sell
        } else {
            OrderSide::Buy
        };
        let amount = clean(o.size.unwrap_or_default().0 * m.contract_size.unwrap_or(1.0));
        let filled = clean(o.filled_size.0 * m.contract_size.unwrap_or(1.0));
        let status = match o.state.as_ref() {
            "filled" | "effective" => OrderStatus::Closed,
            "canceled" | "partially_canceled" | "order_failed" => OrderStatus::Canceled,
            _ => OrderStatus::Open,
        };
        let base = Order {
            id: o.order_id.to_string(),
            parent_id: None,
            status,
            symbol: m.symbol.clone(),
            kind: OrderType::Limit,
            side,
            price: o.price.0,
            amount,
            filled,
            remaining: clean(amount - filled),
            reduce_only: o.reduce_only.is_some_and(|value| value.0),
            close: None,
            client_order_id: (!o.client_order_id.is_empty()).then(|| o.client_order_id.to_string()),
            time_in_force: Some(if o.order_type == "post_only" {
                TimeInForce::PostOnly
            } else {
                TimeInForce::GoodTillCancel
            }),
            last_update: cx.now,
            trigger_type: None,
            take_profit: None,
            stop_loss: None,
            extra: Some(OrderExtra {
                remaining_native: o.size.map(|size| clean(size.0 - o.filled_size.0)),
                filled_in_placement_units: Some(o.filled_size.0),
                // BloFin's cancel names no cause, and positions cannot prove one (its
                // streams are unordered), so no reject reason is inferred.
                ..OrderExtra::default()
            }),
        };
        // Reduce-only triggers are Conditional too, keeping `reduce_only`; TP/SL
        // rows on this channel carry `tpslId` and orderType `conditional`.
        if o.tpsl_id.is_empty()
            && o.order_type == "trigger"
            && !o.algo_id.is_empty()
            && o.trigger_price.0 > 0.0
        {
            let whole_position = o.size.unwrap_or_default().0 == -1.0;
            let amount = if whole_position { 0.0 } else { amount };
            return vec![Order {
                id: o.algo_id.to_string(),
                kind: OrderType::Conditional,
                price: o.trigger_price.0,
                amount,
                close: whole_position.then_some(true),
                filled: 0.0,
                remaining: amount,
                time_in_force: None,
                ..base
            }];
        }
        if !o.tpsl_id.is_empty() {
            return [
                (
                    OrderType::TakeProfit,
                    o.tp_trigger_price.unwrap_or_default().0,
                    "take_profit",
                ),
                (
                    OrderType::StopLoss,
                    o.sl_trigger_price.unwrap_or_default().0,
                    "stop_loss",
                ),
            ]
            .into_iter()
            .filter(|(_, p, _)| *p > 0.0)
            .map(|(kind, price, suffix)| Order {
                id: format!("{}__{suffix}", o.tpsl_id),
                kind,
                price,
                side: if o.order_id.is_empty() {
                    side
                } else {
                    side.opposite()
                },
                reduce_only: true,
                filled: 0.0,
                remaining: amount,
                time_in_force: None,
                ..base.clone()
            })
            .collect();
        }
        // `pre_tp_sl` is an ordinary order with its bracket attached.
        if o.order_id.is_empty() || !matches!(o.order_category.as_ref(), "normal" | "pre_tp_sl") {
            return vec![];
        }
        vec![Order {
            kind: if matches!(o.order_type.as_ref(), "market" | "optimal_limit_ioc") {
                OrderType::Market
            } else {
                OrderType::Limit
            },
            ..base
        }]
    }
    fn native_source<'a>(
        sources: &'a HashMap<String, Source>,
        source: &Source,
    ) -> Option<(&'a String, &'a Source)> {
        let legs =
            ["stop_loss", "take_profit"].map(|suffix| format!("{}__{suffix}", source.tpsl_id));
        let mut candidates = legs
            .iter()
            .filter_map(|id| sources.get_key_value(id))
            .filter(|(_, prior)| prior.tpsl_id == source.tpsl_id);
        let first = candidates.next()?;
        if source.same_native_order(first.1) {
            Some(first)
        } else {
            candidates
                .find(|(_, prior)| source.same_native_order(prior))
                .or(Some(first))
        }
    }

    #[inline(never)]
    fn census_order(
        &self,
        cx: &Cx<'_, Pending>,
        row: &mut OrderRow<'_>,
        family: u8,
    ) -> (Source, Vec<Order>, [bool; 2], bool) {
        if row.size.is_some_and(|size| !size.0.is_finite()) {
            if family != 1 {
                return (Self::source(row), Vec::new(), [false; 2], true);
            }
            row.size = None;
        }
        let mut source = Self::source(row);
        let prior = match family {
            0 => self.account.sources.get_key_value(row.order_id.as_ref()),
            1 => Self::native_source(&self.account.sources, &source),
            _ => self.account.sources.get_key_value(row.algo_id.as_ref()),
        };
        let stored = prior
            .and_then(|(id, _)| cx.store.order(id))
            .filter(|order| {
                cx.store
                    .market(&order.symbol)
                    .is_some_and(|market| market.id == source.inst_id)
            });
        let new_caller = stored.is_some_and(|order| {
            !row.client_order_id.is_empty()
                && order
                    .client_order_id
                    .as_deref()
                    .is_some_and(|caller| caller != row.client_order_id)
        });
        if new_caller
            && matches!(
                row.state.as_ref(),
                "filled" | "effective" | "canceled" | "partially_canceled" | "order_failed"
            )
        {
            return (source, Vec::new(), [false; 2], true);
        }
        if row.client_order_id.is_empty()
            && let Some(caller) = stored.and_then(|order| order.client_order_id.as_ref())
        {
            row.client_order_id = caller.clone().into();
        }
        let prior = prior.filter(|_| !new_caller);
        if family == 0 && row.size.is_none_or(|size| size.0 <= 0.0) {
            return (source, Vec::new(), [false; 2], false);
        }
        let mut cleared = [false; 2];
        if family == 1
            && prior.is_none()
            && matches!(
                row.state.as_ref(),
                "filled" | "effective" | "canceled" | "partially_canceled" | "order_failed"
            )
        {
            return (source, Vec::new(), cleared, false);
        }
        if prior.is_some_and(|(_, prior)| !source.same_native_order(prior)) {
            return (source, Vec::new(), cleared, true);
        }
        if let Some((id, prior)) = prior.filter(|(_, prior)| source.same_native_order(prior)) {
            if source.algo_id.is_empty() {
                source.algo_id.clone_from(&prior.algo_id);
            } else if !prior.algo_id.is_empty() && source.algo_id != prior.algo_id {
                return (source, Vec::new(), cleared, true);
            }
            if family == 1
                && !source.order_id.is_empty()
                && !prior.order_id.is_empty()
                && source.order_id != prior.order_id
            {
                return (source, Vec::new(), cleared, true);
            }
            let attachment = row.attachment();
            // A REST trigger row lists its attached legs whole: a leg it omits, or an
            // empty or null list, means the leg is gone.
            let listed_none = row.lists_no_attachment();
            let omitted = |field: fn(&Attachment<'_>) -> Option<Number>| {
                (family == 2 && (listed_none || attachment.is_some_and(|leg| field(leg).is_none())))
                    .then_some(Number(0.0))
            };
            let tp = attached_leg(row.tp_trigger_price, attachment, |leg| leg.tp_trigger_price)
                .or_else(|| omitted(|leg| leg.tp_trigger_price));
            let sl = attached_leg(row.sl_trigger_price, attachment, |leg| leg.sl_trigger_price)
                .or_else(|| omitted(|leg| leg.sl_trigger_price));
            source.tp = tp.map_or(prior.tp, |price| price.0);
            source.sl = sl.map_or(prior.sl, |price| price.0);
            // A retained leg keeps an execution price the row does not prove; a cleared
            // leg's execution price goes with it.
            if source.tp > 0.0
                && attached_leg(row.tp_order_price, attachment, |leg| leg.tp_order_price).is_none()
            {
                source.tp_order_price = prior.tp_order_price;
            }
            if source.sl > 0.0
                && attached_leg(row.sl_order_price, attachment, |leg| leg.sl_order_price).is_none()
            {
                source.sl_order_price = prior.sl_order_price;
            }
            if family == 1 && row.order_id.is_empty() {
                row.order_id = prior.order_id.clone().into();
                source.order_id.clone_from(&prior.order_id);
            }
            source
                .linked_parent_caller
                .clone_from(&prior.linked_parent_caller);
            if let Some(order) = cx.store.order(id) {
                if row.reduce_only.is_none() {
                    row.reduce_only = Some(crate::wire::Boolean(order.reduce_only));
                }
                Self::inherit_order_size_and_side(row, order, family == 1);
            }
            if family == 1 {
                cleared = [
                    tp.is_some_and(|price| price.0 == 0.0)
                        && (prior.tp > 0.0 || !source.order_id.is_empty()),
                    sl.is_some_and(|price| price.0 == 0.0)
                        && (prior.sl > 0.0 || !source.order_id.is_empty()),
                ];
            }
        }
        if family == 1 {
            row.tp_trigger_price = Some(Number(source.tp));
            row.sl_trigger_price = Some(Number(source.sl));
        }
        if family == 1 && source.linked_parent_caller.is_none() {
            source.linked_parent_caller = cx
                .store
                .order(&source.order_id)
                .filter(|parent| {
                    cx.store
                        .market(&parent.symbol)
                        .is_some_and(|market| market.id == source.inst_id)
                })
                .map(|parent| parent.client_order_id.clone());
        }
        (source, self.map_orders(cx, row), cleared, false)
    }

    fn inherit_order_size_and_side(row: &mut OrderRow<'_>, order: &Order, native: bool) {
        if row.size.is_none() {
            row.size = order.extra.as_ref().and_then(|extra| {
                extra.remaining_native.map(|remaining| {
                    Number(remaining + extra.filled_in_placement_units.unwrap_or_default())
                })
            });
        }
        if row.side.is_empty() {
            let side = if native && !row.order_id.is_empty() {
                order.side.opposite()
            } else {
                order.side
            };
            row.side = if side == OrderSide::Sell {
                "sell"
            } else {
                "buy"
            }
            .into();
        }
    }

    #[inline(never)]
    fn source(o: &OrderRow<'_>) -> Source {
        let attached = o.attachment();
        let (tp_type, sl_type) = attached.map_or(("", ""), |a| {
            (
                a.tp_trigger_price_type.as_ref(),
                a.sl_trigger_price_type.as_ref(),
            )
        });
        let leg = |own, field| attached_leg(own, attached, field).unwrap_or_default().0;
        Source {
            linked_parent_caller: None,
            execution_baseline: (
                o.filled_size.0,
                (o.average_price.0 > 0.0 || o.filled_size.0 == 0.0)
                    .then_some(o.filled_size.0 * o.average_price.0),
            ),
            inst_id: o.inst_id.to_string(),
            margin_mode: o.margin_mode.to_string(),
            position_side: o.position_side.to_string(),
            order_id: o.order_id.to_string(),
            tpsl_id: o.tpsl_id.to_string(),
            algo_id: o.algo_id.to_string(),
            trigger_price_type: o.trigger_price_type.to_string(),
            order_price: o.order_price.0,
            tp: leg(o.tp_trigger_price, |a| a.tp_trigger_price),
            sl: leg(o.sl_trigger_price, |a| a.sl_trigger_price),
            tp_type: if o.tp_trigger_price_type.is_empty() {
                tp_type.to_owned()
            } else {
                o.tp_trigger_price_type.to_string()
            },
            sl_type: if o.sl_trigger_price_type.is_empty() {
                sl_type.to_owned()
            } else {
                o.sl_trigger_price_type.to_string()
            },
            tp_reference_seq: 0,
            sl_reference_seq: 0,
            tp_order_price: leg(o.tp_order_price, |a| a.tp_order_price),
            sl_order_price: leg(o.sl_order_price, |a| a.sl_order_price),
        }
    }
    fn map_position(&self, cx: &Cx<'_, Pending>, p: &PositionRow<'_>) -> Option<Position> {
        if !p.inst_type.is_empty() && !p.inst_type.eq_ignore_ascii_case("SWAP") {
            return None;
        }
        let m = cx.store.market_by_id(&p.inst_id)?;
        let contracts = clean(p.positions.0 * m.contract_size.unwrap_or(1.0));
        let side = if p.position_side == "short" || (p.position_side == "net" && contracts < 0.0) {
            PositionSide::Short
        } else {
            PositionSide::Long
        };
        let mode = if p.position_side == "net" {
            PositionMode::Oneway
        } else {
            PositionMode::Hedged
        };
        let id = if mode == PositionMode::Oneway {
            m.symbol.clone()
        } else {
            format!(
                "{}:{}",
                m.symbol,
                if side == PositionSide::Long {
                    "long"
                } else {
                    "short"
                }
            )
        };
        let existing = cx.store.position(&id);
        let leverage = if p.leverage.0 > 0.0 {
            p.leverage.0
        } else {
            existing
                .map(|p| p.leverage)
                .filter(|v| v.is_finite() && *v > 0.0)
                .or_else(|| {
                    cx.store
                        .setting(&m.symbol)
                        .map(|s| {
                            if mode == PositionMode::Hedged {
                                if side == PositionSide::Long {
                                    s.buy_leverage
                                } else {
                                    s.sell_leverage
                                }
                                .unwrap_or(s.leverage)
                            } else {
                                s.leverage
                            }
                        })
                        .filter(|v| v.is_finite() && *v > 0.0)
                })
                .unwrap_or(0.0)
        };
        Some(Position {
            id,
            symbol: m.symbol.clone(),
            side,
            entry_price: if contracts != 0.0 {
                p.average_price.0
            } else {
                0.0
            },
            notional: num::adjust((contracts * p.mark_price.0).abs(), m.precision.price),
            leverage,
            margin_type: Some(if p.margin_mode == "isolated" {
                MarginType::Isolated
            } else {
                MarginType::Cross
            }),
            position_mode: Some(mode),
            unrealized_pnl: num::adjust(p.unrealized_pnl.0, m.precision.price),
            realized_pnl: None,
            contracts: contracts.abs(),
            liquidation_price: p
                .liquidation_price
                .parse::<f64>()
                .ok()
                .filter(|p| p.is_finite())
                .unwrap_or_else(|| existing.map_or(0.0, |p| p.liquidation_price)),
            margin_size: None,
            last_update: None,
        })
    }
    fn commit_positions(&mut self, cx: &mut Cx<'_, Pending>, positions: Vec<Position>) {
        for p in &positions {
            cx.store.update_setting(&p.symbol, |s| {
                if p.position_mode == Some(PositionMode::Hedged) {
                    if p.side == PositionSide::Long {
                        s.buy_leverage = Some(p.leverage);
                    } else {
                        s.sell_leverage = Some(p.leverage);
                    }
                } else {
                    s.buy_leverage = Some(p.leverage);
                    s.sell_leverage = Some(p.leverage);
                }
                s.leverage = s.buy_leverage.or(s.sell_leverage).unwrap_or(p.leverage);
                s.margin_type = p.margin_type;
            });
        }
        // Position margin overrides apply only while that symbol is open. A
        // close (including omission from a full snapshot) restores the account
        // default without losing the symbol's last confirmed leverage.
        if let Some(margin) = self.account.margin {
            let open: HashSet<_> = positions
                .iter()
                .filter(|position| position.contracts > 0.0)
                .map(|position| position.symbol.as_str())
                .collect();
            let closed: Vec<_> = cx
                .store
                .markets()
                .iter()
                .filter(|market| !open.contains(market.symbol.as_str()))
                .filter(|market| {
                    cx.store
                        .setting(&market.symbol)
                        .is_some_and(|setting| setting.margin_type != Some(margin))
                })
                .map(|market| market.symbol.clone())
                .collect();
            for symbol in closed {
                cx.store
                    .update_setting(&symbol, |setting| setting.margin_type = Some(margin));
            }
        }
        cx.store.set_positions(
            positions
                .into_iter()
                .filter(|p| p.contracts != 0.0 || p.notional != 0.0)
                .collect(),
        );
    }
    pub(crate) fn account_item(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &mut Request,
        item: &str,
    ) {
        match request {
            Request::Positions {
                positions,
                used,
                upnl,
                failed,
                unlisted,
                ..
            } => match serde_json::from_str::<PositionRow<'_>>(item) {
                Ok(p) => {
                    cx.store.invalidate_positions();
                    self.account.position_skips.forget(p.inst_id.as_ref());
                    if (p.inst_type.is_empty() || p.inst_type.eq_ignore_ascii_case("SWAP"))
                        && p.positions.0 != 0.0
                        && cx.store.market_by_id(&p.inst_id).is_none()
                    {
                        if self.malformed_markets.contains(p.inst_id.as_ref()) {
                            *failed = true;
                            cx.notice(Level::Warn, code::SNAPSHOT_DISCARDED, "BloFin owned position has unavailable market metadata; preserving account snapshot");
                            return;
                        }
                        // As the stream does, account totals still cover the native row.
                        *used += p.maintenance_margin.0;
                        *upnl += p.unrealized_pnl.0;
                        cx.notice(
                            Level::Warn,
                            code::ROW_SKIPPED,
                            format!(
                                "Skipping BloFin position on uncatalogued market {}",
                                p.inst_id
                            ),
                        );
                        unlisted.push(p.inst_id.to_string());
                        return;
                    }
                    if p.positions.0 != 0.0 && cx.store.market_by_id(&p.inst_id).is_none() {
                        unlisted.push(p.inst_id.to_string());
                    }
                    if let Some(position) = self.map_position(cx, &p) {
                        *used += p.maintenance_margin.0;
                        *upnl += position.unrealized_pnl;
                        positions.push(position);
                    } else if p.positions.0 != 0.0
                        && (p.inst_type.is_empty() || p.inst_type.eq_ignore_ascii_case("SWAP"))
                    {
                        positions.reject(Some(p.inst_id.to_string()));
                    }
                }
                Err(_) => {
                    cx.store.invalidate_positions();
                    self.reject_position(cx, positions, failed, unlisted, item);
                }
            },
            Request::Balance { wallet, failed, .. } => match serde_json::from_str::<AssetRow>(item)
            {
                Ok(b) => *wallet += b.balance.0,
                Err(_) => *failed = true,
            },
            Request::Orders {
                family,
                last_cursor,
                page_rows,
                rows,
                sources,
                failed,
                ..
            } => match serde_json::from_str::<OrderRow<'_>>(item) {
                Ok(mut o) => {
                    o.drop_trigger_tpsl_alias();
                    for id in [&o.order_id, &o.tpsl_id, &o.algo_id] {
                        self.account.order_skips.forget(id.as_ref());
                    }
                    if (o.inst_type.is_empty() || o.inst_type.eq_ignore_ascii_case("SWAP"))
                        && !matches!(
                            o.state.as_ref(),
                            "filled"
                                | "effective"
                                | "canceled"
                                | "partially_canceled"
                                | "order_failed"
                        )
                        && cx.store.market_by_id(&o.inst_id).is_none()
                    {
                        if self.malformed_markets.contains(o.inst_id.as_ref()) {
                            *failed = true;
                            cx.notice(Level::Warn, code::SNAPSHOT_DISCARDED, "BloFin working order has unavailable market metadata; preserving order snapshot");
                            return;
                        }
                        // Still counted for paging; it maps to no stored order.
                        cx.notice(
                            Level::Warn,
                            code::ROW_SKIPPED,
                            format!("Skipping BloFin order on uncatalogued market {}", o.inst_id),
                        );
                    }
                    *page_rows += 1;
                    *last_cursor = match family {
                        0 => o.order_id.to_string(),
                        1 => o.tpsl_id.to_string(),
                        _ => o.algo_id.to_string(),
                    };
                    if last_cursor.is_empty() {
                        *failed = true;
                    }
                    let (source, mapped, cleared, conflict) =
                        self.census_order(cx, &mut o, *family);
                    let working = !matches!(
                        o.state.as_ref(),
                        "filled" | "effective" | "canceled" | "partially_canceled" | "order_failed"
                    );
                    let market = (o.inst_type.is_empty()
                        || o.inst_type.eq_ignore_ascii_case("SWAP"))
                    .then(|| cx.store.market_by_id(&o.inst_id).map(|m| m.symbol.clone()))
                    .flatten();
                    // A working order on this account's market that maps to nothing (an
                    // unsupported category or type) is still there: its stored copies
                    // stay, and the census proves nothing for its market.
                    if conflict
                        || (mapped.is_empty()
                            && !cleared.contains(&true)
                            && working
                            && market.is_some())
                    {
                        let mut ids = Vec::new();
                        for base in [&o.order_id, &o.tpsl_id] {
                            if !base.is_empty() {
                                ids.extend(
                                    ["take_profit", "stop_loss"]
                                        .map(|suffix| format!("{base}__{suffix}")),
                                );
                            }
                        }
                        ids.extend(
                            [&o.order_id, &o.algo_id]
                                .into_iter()
                                .filter(|id| !id.is_empty())
                                .map(|id| id.to_string()),
                        );
                        if ids.is_empty() {
                            rows.reject(None);
                        }
                        for id in ids {
                            if conflict && let Some(order) = cx.store.order(&id) {
                                self.account.census_unproven.push(order.symbol.clone());
                            }
                            rows.reject(Some(id));
                        }
                        if let Some(symbol) = market {
                            self.account.census_unproven.push(symbol);
                        }
                        cx.notice(
                            Level::Warn,
                            code::ROW_SKIPPED,
                            format!("BloFin working order {last_cursor} maps to no supported order; its stored copies stay"),
                        );
                    }
                    if !source.order_id.is_empty() && cleared.contains(&true) {
                        let mut clear = source.clone();
                        clear.tp = 0.0;
                        clear.sl = 0.0;
                        for (suffix, removed) in
                            ["take_profit", "stop_loss"].into_iter().zip(cleared)
                        {
                            if removed {
                                sources.insert(format!("{}__{suffix}", o.tpsl_id), clear.clone());
                            }
                        }
                    }
                    for order in mapped {
                        sources.insert(order.id.clone(), source.clone());
                        rows.push(order);
                    }
                }
                Err(_) => {
                    let Some(cursor) = self.reject_order(cx, *family, rows, item) else {
                        *failed = true;
                        return;
                    };
                    // Still counted for paging; its stored copies stay.
                    *page_rows += 1;
                    *last_cursor = cursor;
                }
            },
            _ => {}
        }
    }
    /// Rejects an undecodable position row by its instrument's legs. A row on a
    /// catalogue-malformed market holds the snapshot; one on a filtered market is skipped.
    fn reject_position(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        positions: &mut SnapshotBuilder<String, Position>,
        failed: &mut bool,
        unlisted: &mut Vec<String>,
        item: &str,
    ) {
        let row = serde_json::from_str::<RowIdentity<'_>>(item).unwrap_or_default();
        if row
            .inst_type
            .as_deref()
            .is_some_and(|t| !t.is_empty() && !t.eq_ignore_ascii_case("SWAP"))
        {
            // Its quantity is unreadable, so an uncatalogued row is listed.
            if let Some(inst_id) = row.inst_id.as_deref().filter(|id| !id.is_empty())
                && cx.store.market_by_id(inst_id).is_none()
            {
                unlisted.push(inst_id.to_owned());
            }
            return;
        }
        let inst_id = row.inst_id.as_deref().unwrap_or_default();
        let skips = &mut self.account.position_skips;
        if inst_id.is_empty() {
            let level = skip_level(!cx.store.positions().is_empty());
            let message = "BloFin skipped malformed position row without an instrument";
            log_skip(cx, skips, "", level, message);
            positions.reject(None);
            return;
        }
        let Some(symbol) = cx.store.market_by_id(inst_id).map(|m| m.symbol.clone()) else {
            if self.malformed_markets.contains(inst_id) {
                *failed = true;
            } else {
                unlisted.push(inst_id.to_owned());
            }
            return;
        };
        let ids = match row.position_side.as_deref() {
            Some("net") => vec![symbol.clone()],
            Some(side @ ("long" | "short")) => vec![format!("{symbol}:{side}")],
            _ => vec![
                symbol.clone(),
                format!("{symbol}:long"),
                format!("{symbol}:short"),
            ],
        };
        let level = skip_level(ids.iter().any(|id| cx.store.position(id).is_some()));
        let message = format!("BloFin skipped malformed position row {inst_id}");
        log_skip(cx, skips, inst_id, level, message);
        for id in ids {
            positions.reject(Some(id));
        }
    }
    /// Rejects an undecodable order row by every id it may map to and returns its paging
    /// cursor; None (the read fails) when it names no cursor or a catalogue-malformed market.
    fn reject_order(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        family: u8,
        rows: &mut SnapshotBuilder<String, Order>,
        item: &str,
    ) -> Option<String> {
        let row = serde_json::from_str::<RowIdentity<'_>>(item).ok()?;
        if let Some(inst_id) = row.inst_id.as_deref().filter(|id| !id.is_empty())
            && cx.store.market_by_id(inst_id).is_none()
            && self.malformed_markets.contains(inst_id)
        {
            return None;
        }
        let text = |id: &Option<Str<'_>>| id.as_deref().unwrap_or_default().to_owned();
        let (order_id, tpsl_id, algo_id) =
            (text(&row.order_id), text(&row.tpsl_id), text(&row.algo_id));
        let cursor = match family {
            0 => order_id.clone(),
            1 => tpsl_id.clone(),
            _ => algo_id.clone(),
        };
        if cursor.is_empty() {
            return None;
        }
        let mut ids = vec![];
        for base in [&order_id, &tpsl_id] {
            if !base.is_empty() {
                ids.extend(["take_profit", "stop_loss"].map(|suffix| format!("{base}__{suffix}")));
            }
        }
        ids.extend([order_id, algo_id].into_iter().filter(|id| !id.is_empty()));
        let stored = ids.iter().any(|id| cx.store.order(id).is_some());
        if !stored {
            match row.inst_id.as_deref().filter(|id| !id.is_empty()) {
                // A market this account cannot trade cannot hold its placement.
                Some(inst_id) => self
                    .account
                    .census_unproven
                    .extend(cx.store.market_by_id(inst_id).map(|m| m.symbol.clone())),
                None => self.account.census_unproven.push(String::new()),
            }
        }
        let level = skip_level(stored);
        let message = format!("BloFin skipped malformed order row {cursor}");
        log_skip(cx, &mut self.account.order_skips, &cursor, level, message);
        for id in ids {
            if let Some(instrument) = row.inst_id.as_deref().filter(|id| !id.is_empty())
                && let Some(order) = cx.store.order(&id)
                && cx
                    .store
                    .market(&order.symbol)
                    .is_some_and(|market| market.id != instrument)
            {
                self.account.census_unproven.push(order.symbol.clone());
                if let Some(market) = cx.store.market_by_id(instrument) {
                    self.account.census_unproven.push(market.symbol.clone());
                }
            }
            rows.reject(Some(id));
        }
        Some(cursor)
    }
    pub(crate) fn account_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        if let Err(e) = check(&response) {
            let gate = match request {
                Request::Margin { .. } => Some(StartupRead::Margin),
                Request::Mode { .. } => Some(StartupRead::Mode),
                _ => None,
            };
            if let Some(read) = gate.filter(|&read| !self.setting_loaded(read)) {
                // settings_rejected already counted this answer; retry without resetting it.
                if !self.settings_rejected(cx, read, response.body) {
                    if response.body.contains("152401") || response.body.contains("152406") {
                        self.account.auth_failures += 1;
                    }
                    let pause = rate_limit_pause_ms(&response, RATE_LIMIT_PAUSE_MS);
                    self.setting_retry(cx, read, pause);
                    cx.retried_failure("blofin.account:977", e);
                }
                return;
            }
            if response.body.contains("152401") || response.body.contains("152406") {
                self.account.auth_failures += 1;
            }
            self.account.read_error = read_refusal(&response, &e);
            self.account_failed(cx, request, &e);
            self.account.read_error = None;
            return;
        }
        self.account.auth_failures = 0;
        match request {
            Request::Margin { revision } => {
                if let Ok(Data { data: m }) =
                    serde_json::from_str::<Data<ModeRow<'_>>>(response.body)
                {
                    if !matches!(m.margin_mode.as_ref(), "cross" | "isolated") {
                        cx.notice(
                            Level::Error,
                            code::STREAM_MALFORMED,
                            "Malformed BloFin margin mode",
                        );
                        self.setting_unsettled(cx, StartupRead::Margin);
                        return;
                    }
                    if revision == self.account.settings_revision {
                        self.account.margin = Some(if m.margin_mode == "isolated" {
                            MarginType::Isolated
                        } else {
                            MarginType::Cross
                        });
                        let symbols: Vec<_> = cx
                            .store
                            .markets()
                            .iter()
                            .map(|m| m.symbol.clone())
                            .collect();
                        for symbol in symbols {
                            cx.store
                                .update_setting(&symbol, |s| s.margin_type = self.account.margin);
                        }
                    }
                    self.setting_unsettled(cx, StartupRead::Margin);
                    self.bootstrap_account(cx);
                } else {
                    cx.notice(
                        Level::Error,
                        code::STREAM_MALFORMED,
                        "Malformed BloFin margin mode",
                    );
                    self.setting_unsettled(cx, StartupRead::Margin);
                }
            }
            Request::Mode { revision } => {
                if let Ok(Data { data: m }) =
                    serde_json::from_str::<Data<ModeRow<'_>>>(response.body)
                {
                    if !matches!(m.position_mode.as_ref(), "net_mode" | "long_short_mode") {
                        cx.notice(
                            Level::Error,
                            code::STREAM_MALFORMED,
                            "Malformed BloFin position mode",
                        );
                        self.setting_unsettled(cx, StartupRead::Mode);
                        return;
                    }
                    if revision == self.account.settings_revision {
                        cx.store.set_hedged(m.position_mode == "long_short_mode");
                        self.account.mode_loaded = true;
                    }
                    self.setting_unsettled(cx, StartupRead::Mode);
                    self.bootstrap_account(cx);
                } else {
                    cx.notice(
                        Level::Error,
                        code::STREAM_MALFORMED,
                        "Malformed BloFin position mode",
                    );
                    self.setting_unsettled(cx, StartupRead::Mode);
                }
            }
            Request::Positions {
                positions,
                positions_revision,
                read,
                ..
            } if positions.rejected() > 0 => {
                // Used margin and UPnL sum the rows, so the balance waits for a clean read.
                self.account.account_busy = false;
                if positions_revision == self.account.positions_revision {
                    // A rejected row cannot prove its position flat; keep the stored copy.
                    let positions =
                        positions.commit(cx.store.positions().iter().cloned(), |p| p.id.clone());
                    self.commit_positions(cx, positions);
                }
                let error = VenueError::new("BloFin positions: a row could not be mapped");
                self.account.fresh_positions.failed(cx, 0, read, &error);
                self.read_fresh_positions_again(cx, read);
            }
            Request::Positions {
                positions,
                used,
                upnl,
                positions_revision,
                balance_revision,
                failed: false,
                read,
                unlisted,
            } => self.private_read(
                cx,
                "/api/v1/asset/balances?accountType=futures",
                Request::Balance {
                    positions,
                    used,
                    upnl,
                    wallet: 0.0,
                    positions_revision,
                    balance_revision,
                    failed: false,
                    read,
                    unlisted,
                },
                true,
            ),
            Request::Balance {
                positions,
                used,
                upnl,
                wallet,
                positions_revision,
                balance_revision,
                failed: false,
                read,
                unlisted,
            } => {
                self.account.account_busy = false;
                if positions_revision == self.account.positions_revision {
                    self.account.position_skips.clear();
                    self.commit_positions(cx, positions.commit([], |p| p.id.clone()));
                    cx.store.reconcile_positions(unlisted.is_empty());
                    self.account
                        .fresh_positions
                        .committed(cx, 0, read, &unlisted);
                }
                self.read_fresh_positions_again(cx, read);
                if balance_revision == self.account.balance_revision {
                    let used = round_usd(used);
                    let upnl = round_usd(upnl);
                    cx.store.set_balance(Balance {
                        used,
                        upnl,
                        free: clean(clean(round_usd(wallet) + upnl) - used),
                        total: round_usd(wallet),
                    });
                }
            }
            Request::Orders {
                family,
                page,
                attempt,
                cursor,
                last_cursor,
                page_rows,
                rows,
                mut sources,
                snapshot,
                reconcile,
                uncertainty_generation,
                read_epoch,
                failed: false,
            } => {
                match cx.order_read_mark() {
                    Some(read) => {
                        self.account.census_read = Some(
                            self.account
                                .census_read
                                .map_or(read, |earliest| earliest.earliest(read)),
                        );
                    }
                    None => self.account.census_read_lost = true,
                }
                if page_rows > 0 {
                    if page >= 49 || cursor == last_cursor {
                        self.account_failed(
                            cx,
                            Request::Orders {
                                family,
                                page,
                                attempt,
                                cursor,
                                last_cursor,
                                page_rows,
                                rows,
                                sources,
                                snapshot,
                                reconcile,
                                uncertainty_generation,
                                read_epoch,
                                failed: true,
                            },
                            "BloFin pending order pagination did not advance",
                        );
                        return;
                    }
                    self.orders_page(
                        cx,
                        Request::Orders {
                            family,
                            page: page + 1,
                            attempt,
                            cursor: last_cursor,
                            last_cursor: String::new(),
                            page_rows: 0,
                            rows,
                            sources,
                            snapshot,
                            reconcile,
                            uncertainty_generation,
                            read_epoch,
                            failed: false,
                        },
                    );
                } else if family < 2 {
                    self.orders_page(
                        cx,
                        Request::Orders {
                            family: family + 1,
                            page: 0,
                            attempt,
                            cursor: String::new(),
                            last_cursor: String::new(),
                            page_rows: 0,
                            rows,
                            sources,
                            snapshot,
                            reconcile,
                            uncertainty_generation,
                            read_epoch,
                            failed: false,
                        },
                    );
                } else {
                    self.account.orders_busy = false;
                    if !self.account.orders_seeded {
                        // Even when newer WS state rejects this store snapshot, its
                        // complete cumulative rows still prove execution prefixes.
                        self.seed_startup_executions(cx, rows.rows(), &sources);
                    }
                    let clean = rows.rejected() == 0;
                    let census_read = self
                        .account
                        .census_read
                        .take()
                        .filter(|_| !std::mem::take(&mut self.account.census_read_lost));
                    let current: Vec<Order> = cx.store.orders().to_vec();
                    let accepted = rows.rows().len();
                    let mut rows = rows.commit(current.iter().cloned(), |o| o.id.clone());
                    // Stored copies kept for rejected rows bypass the snapshot's own rules.
                    let mut kept = rows.split_off(accepted);
                    for order in &current {
                        if matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
                            && let Some(market) = cx.store.market(&order.symbol)
                        {
                            self.account.remember_canceled_identity(
                                &market.id,
                                terminal_family(order),
                                &order.id,
                                order.client_order_id.as_deref(),
                            );
                        }
                    }
                    for order in &rows {
                        if let Some(previous) =
                            current.iter().find(|previous| previous.id == order.id)
                        {
                            self.account.adopt_execution_caller(previous, order);
                        }
                    }
                    rows.retain(|order| {
                        !self.order_terminal(cx.store, order)
                            && (order
                                .extra
                                .as_ref()
                                .and_then(|extra| extra.filled_in_placement_units)
                                .unwrap_or(0.0)
                                >= self.filled_native(
                                    &order.symbol,
                                    terminal_family(order),
                                    &order.id,
                                    order.client_order_id.as_deref(),
                                )
                                || current.iter().any(|existing| {
                                    existing.id == order.id
                                        && existing.symbol == order.symbol
                                        && terminal_family(existing) == terminal_family(order)
                                        && existing.client_order_id == order.client_order_id
                                }))
                    });
                    let retained: HashSet<_> = rows.iter().map(|order| order.id.clone()).collect();
                    let cleared: Vec<_> = sources
                        .iter()
                        .filter(|(id, source)| {
                            !retained.contains(*id)
                                && !source.tpsl_id.is_empty()
                                && source.tp == 0.0
                                && source.sl == 0.0
                        })
                        .map(|(id, source)| {
                            (
                                source.order_id.clone(),
                                source.inst_id.clone(),
                                source.linked_parent_caller.clone(),
                                id.ends_with("__stop_loss"),
                            )
                        })
                        .collect();
                    sources.retain(|id, _| retained.contains(id));
                    for order in &mut rows {
                        if let Some(existing) = current
                            .iter()
                            .find(|existing| {
                                existing.id == order.id
                                    && existing.symbol == order.symbol
                                    && terminal_family(existing) == terminal_family(order)
                                    && existing.client_order_id == order.client_order_id
                            })
                            .filter(|existing| existing.filled > order.filled)
                        {
                            *order = existing.clone();
                            if let Some(source) = self.account.sources.get(&order.id) {
                                sources.insert(order.id.clone(), source.clone());
                            }
                        }
                    }
                    for source in sources
                        .values_mut()
                        .filter(|source| !source.tpsl_id.is_empty())
                    {
                        let parent = rows
                            .iter()
                            .find(|parent| {
                                parent.id == source.order_id
                                    && cx
                                        .store
                                        .market(&parent.symbol)
                                        .is_some_and(|market| market.id == source.inst_id)
                            })
                            .map(|parent| parent.client_order_id.clone());
                        source.link_parent(parent);
                    }
                    for (parent, instrument, linked_caller, stop) in cleared {
                        if Source::linked_to_other_caller(
                            linked_caller.as_ref(),
                            rows.iter()
                                .find(|row| row.id == parent)
                                .or_else(|| cx.store.order(&parent)),
                        ) {
                            continue;
                        }
                        if let Some(source) = sources.get_mut(&parent).filter(|source| {
                            source.inst_id == instrument
                                && source.tpsl_id.is_empty()
                                && source.algo_id.is_empty()
                        }) {
                            source.clear_protection(stop);
                        }
                    }
                    kept.retain(|order| !self.order_terminal(cx.store, order));
                    // A kept attached TP/SL leg already stands for its parent's leg.
                    let kept_leg =
                        |parent: &str, kind: OrderType| {
                            kept.iter().any(|leg| {
                                leg.kind == kind
                                    && self.account.sources.get(&leg.id).is_some_and(|s| {
                                        s.order_id == parent && !s.tpsl_id.is_empty()
                                    })
                            })
                        };
                    let observation_seq = self.account.source_writes + 1;
                    for order in &mut rows {
                        if let Some(source) = sources.get_mut(&order.id) {
                            source.observe_references(
                                self.account.sources.get(&order.id).filter(|_| {
                                    cx.store.order(&order.id).is_none_or(|prior| {
                                        prior.client_order_id.is_none()
                                            || order.client_order_id.is_none()
                                            || prior.client_order_id == order.client_order_id
                                    })
                                }),
                                observation_seq,
                            );
                            source.publish_references(order);
                        }
                    }
                    let mut extra = Vec::new();
                    for order in &rows {
                        let Some(source) = sources.get(&order.id) else {
                            continue;
                        };
                        if order.kind != OrderType::Limit
                            || !source.tpsl_id.is_empty()
                            || !source.algo_id.is_empty()
                        {
                            continue;
                        }
                        for (kind, price, suffix) in [
                            (OrderType::TakeProfit, source.tp, "take_profit"),
                            (OrderType::StopLoss, source.sl, "stop_loss"),
                        ] {
                            if price <= 0.0
                                || rows.iter().any(|leg| {
                                    leg.kind == kind
                                        && sources.get(&leg.id).is_some_and(|s| {
                                            s.order_id == order.id && !s.tpsl_id.is_empty()
                                        })
                                })
                                || kept_leg(&order.id, kind)
                            {
                                continue;
                            }
                            let id = format!("{}__{suffix}", order.id);
                            extra.push(Order {
                                id: id.clone(),
                                kind,
                                price,
                                side: order.side.opposite(),
                                parent_id: Some(order.id.clone()),
                                reduce_only: true,
                                filled: 0.0,
                                amount: if order.remaining > 0.0 {
                                    order.remaining
                                } else {
                                    order.amount
                                },
                                remaining: if order.remaining > 0.0 {
                                    order.remaining
                                } else {
                                    order.amount
                                },
                                extra: Some(OrderExtra {
                                    remaining_native: order
                                        .extra
                                        .as_ref()
                                        .and_then(|e| e.remaining_native),
                                    tp_trigger_type: if kind == OrderType::TakeProfit {
                                        Self::reported_trigger(&source.tp_type)
                                    } else {
                                        None
                                    },
                                    sl_trigger_type: if kind == OrderType::StopLoss {
                                        Self::reported_trigger(&source.sl_type)
                                    } else {
                                        None
                                    },
                                    ..OrderExtra::default()
                                }),
                                ..order.clone()
                            });
                        }
                    }
                    extra.retain(|order| !self.order_terminal(cx.store, order));
                    for order in &extra {
                        if let Some(source) = order
                            .parent_id
                            .as_ref()
                            .and_then(|id| sources.get(id))
                            .cloned()
                        {
                            sources.insert(order.id.clone(), source);
                        }
                    }
                    rows.extend(extra);
                    kept.retain(|order| !rows.iter().any(|row| row.id == order.id));
                    for order in &kept {
                        if let Some(source) = self.account.sources.get(&order.id) {
                            sources.insert(order.id.clone(), source.clone());
                        }
                    }
                    rows.extend(kept);
                    // Rows and their sources change together, only for the symbols this
                    // census may replace (docs/plans/RUST_FRAME_FED_READ_COVER.md §4.1).
                    let scope = safe_cex_engine::order_read_cover::OrderReadScope::Account {
                        key: ORDERS_SCOPE,
                        account: &[ORDERS_SCOPE],
                    };
                    let admission = census_read
                        .filter(|_| cx.store.orders_snapshot_current(&snapshot))
                        .and_then(|earliest| {
                            cx.orders_read_refusals_from(earliest, scope, |_| true, &rows)
                                .map(|refused| (earliest, refused))
                        });
                    let mut refused_symbols = Vec::new();
                    let committed = match admission {
                        Some((earliest, refused)) => {
                            if clean {
                                self.account.order_skips.clear();
                            }
                            let symbol_of = |id: &str| {
                                rows.iter()
                                    .chain(current.iter())
                                    .find(|order| order.id == id)
                                    .map(|order| order.symbol.clone())
                            };
                            let held = |id: &str| {
                                symbol_of(id).is_none_or(|symbol| refused.contains(&symbol))
                            };
                            // A refused symbol keeps the sources its kept rows already had.
                            let mut next: HashMap<String, Source> =
                                sources.into_iter().filter(|(id, _)| !held(id)).collect();
                            for (id, source) in &self.account.sources {
                                if held(id) && !next.contains_key(id) {
                                    next.insert(id.clone(), source.clone());
                                }
                            }
                            let mut cover_unproven = self.account.census_unproven.clone();
                            if !clean {
                                cover_unproven.push(String::new());
                            }
                            let committed = cx
                                .commit_orders_read_from(
                                    earliest,
                                    scope,
                                    |_| true,
                                    rows,
                                    &cover_unproven,
                                )
                                .is_some();
                            if committed {
                                self.account.source_writes += 1;
                                let seq = self.account.source_writes;
                                self.account.source_written =
                                    next.keys().map(|id| (id.clone(), seq)).collect();
                                self.account.sources = next;
                                cx.store.set_orders_loaded();
                                refused_symbols = refused;
                                // A fence stands only while its row still reads as proven.
                                let orders = cx.store.orders();
                                self.account.amend_fences.retain(|id, fence| {
                                    orders
                                        .iter()
                                        .any(|order| order.id == *id && fence.holds(order))
                                });
                            }
                            committed
                        }
                        None => false,
                    };
                    if committed {
                        // The last page's token cannot freshen a pre-mark first page.
                        if reconcile
                            && uncertainty_generation == self.account.uncertainty_generation
                        {
                            let mut unproven = std::mem::take(&mut self.account.census_unproven);
                            // A refused symbol's fence waits for a read released after it.
                            let outran = !refused_symbols.is_empty();
                            unproven.extend(refused_symbols);
                            self.account.reconcile_owed = !unproven.is_empty();
                            cx.orders_reconciled_except(&unproven, read_epoch);
                            if outran && self.account.retry.is_none() {
                                self.account.retry = Some((cx.set_timer(CENSUS_FOLLOW_UP_MS), 1));
                            }
                        } else if reconcile {
                            self.account.reconcile_owed = true;
                        }
                    } else {
                        self.account.reconcile_owed |= reconcile;
                        if self.account.retry.is_none() {
                            self.account.retry = Some((cx.set_timer(1_000.0), 1));
                        }
                    }
                    // A reconcile requested behind this snapshot runs now.
                    if !reconcile && self.account.reconcile_owed && self.account.retry.is_none() {
                        self.refresh_orders(cx, 1);
                    }
                }
            }
            other => self.account_failed(cx, other, "Malformed BloFin private response"),
        }
    }
    fn bootstrap_account(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.margin.is_some()
            && self.account.mode_loaded
            && !self.account.startup_started
        {
            self.account.startup_started = true;
            self.refresh_account(cx);
            self.refresh_orders(cx, 1);
        }
    }
    pub(crate) fn account_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        error: &str,
    ) {
        match request {
            Request::Orders {
                attempt, reconcile, ..
            } => {
                self.account.orders_busy = false;
                self.account.reconcile_owed |= reconcile;
                if attempt < 3 && self.account.auth_failures == 0 {
                    self.account.retry =
                        Some((cx.set_timer(1000.0 * f64::from(attempt)), attempt + 1));
                }
            }
            Request::Positions { read, .. } | Request::Balance { read, .. } => {
                self.account.account_busy = false;
                let fresh = self
                    .account
                    .read_error
                    .take()
                    .unwrap_or_else(|| VenueError::new(error));
                self.account.fresh_positions.failed(cx, 0, read, &fresh);
                self.read_fresh_positions_again(cx, read);
            }
            Request::Margin { .. } => self.setting_unsettled(cx, StartupRead::Margin),
            Request::Mode { .. } => self.setting_unsettled(cx, StartupRead::Mode),
        }
        cx.retried_failure("blofin.account:1402", error);
    }
    pub(crate) fn private_message(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        socket: SocketId,
        text: &str,
    ) {
        if text == "pong" {
            return;
        }
        if text == "ping" {
            cx.send(socket, ControlFrame::heartbeat("pong"));
            return;
        }
        let Ok(message) = serde_json::from_str::<Message<'_>>(text) else {
            return;
        };
        if !message.event.is_empty() || !self.account.authenticated {
            return;
        }
        cx.record_socket_topic(&["{\"channel\":\"", &message.arg.channel, "\"}"]);
        match message.arg.channel.as_ref() {
            "orders" | "orders-algo" => {
                // Missing quantity is not an explicit zero proof; a present
                // quantity must retain OrderRow's rejection of malformed/null values.
                fn present_filled_size<'de, D: serde::Deserializer<'de>>(
                    d: D,
                ) -> Result<Option<Number>, D::Error> {
                    Number::deserialize(d).map(Some)
                }
                #[derive(Deserialize)]
                struct StreamOrder<'a> {
                    #[serde(flatten, borrow)]
                    row: OrderRow<'a>,
                    #[serde(rename = "updateTime", default)]
                    updated: Number,
                    #[serde(rename = "reduceOnly", default)]
                    reduce_only: Option<crate::wire::Boolean>,
                    #[serde(rename = "createTime", default)]
                    created: Number,
                    #[serde(
                        rename = "filledSize",
                        default,
                        deserialize_with = "present_filled_size"
                    )]
                    filled: Option<Number>,
                }
                if let Ok(Data { data: rows }) =
                    serde_json::from_str::<Data<Vec<&serde_json::value::RawValue>>>(text)
                {
                    cx.store.invalidate_order_snapshots();
                    for raw in rows {
                        let Ok(StreamOrder {
                            mut row,
                            updated,
                            created,
                            filled,
                            reduce_only,
                        }) = serde_json::from_str::<StreamOrder<'_>>(raw.get())
                        else {
                            cx.notice(
                                Level::Error,
                                code::ROW_SKIPPED,
                                "Malformed BloFin order row; retaining known order",
                            );
                            continue;
                        };
                        if let Some(qty) = filled {
                            row.filled_size = qty;
                        }
                        let omitted_reduce_only = reduce_only.is_none();
                        row.reduce_only = reduce_only;
                        row.drop_trigger_tpsl_alias();
                        let attachment = row.attachment();
                        let tp_price = attached_leg(row.tp_trigger_price, attachment, |leg| {
                            leg.tp_trigger_price
                        });
                        let sl_price = attached_leg(row.sl_trigger_price, attachment, |leg| {
                            leg.sl_trigger_price
                        });
                        let tp_execution =
                            attached_leg(row.tp_order_price, attachment, |leg| leg.tp_order_price);
                        let sl_execution =
                            attached_leg(row.sl_order_price, attachment, |leg| leg.sl_order_price);
                        let mut source = Self::source(&row);
                        source.tp = tp_price.unwrap_or_default().0;
                        source.sl = sl_price.unwrap_or_default().0;
                        source.tp_order_price = tp_execution.unwrap_or_default().0;
                        source.sl_order_price = sl_execution.unwrap_or_default().0;
                        let native = !row.tpsl_id.is_empty();
                        if row.size.is_some_and(|size| !size.0.is_finite()) {
                            if !native {
                                continue;
                            }
                            row.size = None;
                        }
                        let terminal = matches!(
                            row.state.as_ref(),
                            "filled"
                                | "effective"
                                | "canceled"
                                | "partially_canceled"
                                | "order_failed"
                        );
                        let prior_id = if !row.algo_id.is_empty()
                            && (row.order_type == "trigger"
                                || cx
                                    .store
                                    .order(&row.algo_id)
                                    .is_some_and(|order| order.kind == OrderType::Conditional))
                        {
                            Some(row.algo_id.to_string())
                        } else {
                            Some(row.order_id.to_string())
                        };
                        let prior = if native {
                            Self::native_source(&self.account.sources, &source)
                        } else {
                            prior_id.as_ref().and_then(|id| {
                                self.account.sources.get(id).map(|prior| (id, prior))
                            })
                        };
                        if terminal
                            && row.client_order_id.is_empty()
                            && prior
                                .and_then(|(id, _)| cx.store.order(id))
                                .is_some_and(|order| {
                                    order.client_order_id.as_ref().is_some_and(|current| {
                                        self.account.terminal.iter().any(
                                            |(instrument, family, id, caller)| {
                                                *instrument == source.inst_id
                                                    && *family == terminal_family(order)
                                                    && *id == order.id
                                                    && caller
                                                        .as_ref()
                                                        .is_some_and(|caller| caller != current)
                                            },
                                        )
                                    })
                                })
                        {
                            continue;
                        }
                        if native && matches!(row.state.as_ref(), "effective" | "filled") {
                            self.trading
                                .note_protection_execution(&source, &row.client_order_id);
                        }
                        if native && terminal && prior.is_none() {
                            self.account.source_writes += 1;
                            source.observe_references(None, self.account.source_writes);
                            self.retain_terminal_amend_source(&source, None);
                            // A complete owned terminal is remembered so a delayed live frame stays closed.
                            if !row.client_order_id.is_empty() {
                                row.tp_trigger_price = Some(Number(source.tp));
                                row.sl_trigger_price = Some(Number(source.sl));
                                for order in self.map_orders(cx, &row) {
                                    self.account.remember_canceled_identity(
                                        &source.inst_id,
                                        terminal_family(&order),
                                        &order.id,
                                        order.client_order_id.as_deref(),
                                    );
                                }
                            }
                            continue;
                        }
                        if prior.is_some_and(|(_, prior)| {
                            !source.same_native_order(prior)
                                || (native
                                    && ((!source.algo_id.is_empty()
                                        && !prior.algo_id.is_empty()
                                        && source.algo_id != prior.algo_id)
                                        || (!source.order_id.is_empty()
                                            && !prior.order_id.is_empty()
                                            && source.order_id != prior.order_id)))
                        }) {
                            continue;
                        }
                        let new_caller =
                            prior
                                .and_then(|(id, _)| cx.store.order(id))
                                .is_some_and(|order| {
                                    !row.client_order_id.is_empty()
                                        && order
                                            .client_order_id
                                            .as_deref()
                                            .is_some_and(|caller| caller != row.client_order_id)
                                });
                        if new_caller && (terminal || row.state == "partially_filled") {
                            if filled.is_some()
                                && matches!(row.state.as_ref(), "filled" | "partially_filled")
                                && let Some(order) = self.map_orders(cx, &row).into_iter().next()
                                && self
                                    .account
                                    .execution_baseline(&order_execution_key(&order))
                                    .is_some()
                            {
                                self.execution(cx, &row, &order, updated.0, created.0);
                            }
                            continue;
                        }
                        let prior = prior.filter(|_| !new_caller);
                        let known_native = native && prior.is_some();
                        let ordinary = !native && row.algo_id.is_empty();
                        if ordinary && row.size.is_some_and(|size| size.0 <= 0.0) {
                            row.size = None;
                        }
                        if let Some((id, prior)) = prior.filter(|(_, prior)| {
                            prior.inst_id == source.inst_id
                                && prior.tpsl_id == source.tpsl_id
                                && (native || prior.algo_id == source.algo_id)
                        }) {
                            if source.algo_id.is_empty() {
                                source.algo_id.clone_from(&prior.algo_id);
                            }
                            if native && row.order_id.is_empty() {
                                row.order_id = prior.order_id.clone().into();
                                source.order_id.clone_from(&prior.order_id);
                            }
                            source.tp = tp_price.map_or(prior.tp, |price| price.0);
                            source.sl = sl_price.map_or(prior.sl, |price| price.0);
                            if native && terminal {
                                source.tp = tp_price
                                    .filter(|price| price.0 > 0.0)
                                    .map_or(prior.tp, |price| price.0);
                                source.sl = sl_price
                                    .filter(|price| price.0 > 0.0)
                                    .map_or(prior.sl, |price| price.0);
                            }
                            source.tp_order_price =
                                tp_execution.map_or(prior.tp_order_price, |price| price.0);
                            source.sl_order_price =
                                sl_execution.map_or(prior.sl_order_price, |price| price.0);
                            if let Some(order) = cx.store.order(id) {
                                if filled.is_none() {
                                    source.execution_baseline = prior.execution_baseline;
                                    row.filled_size = Number(
                                        self.filled_native(
                                            &order.symbol,
                                            terminal_family(order),
                                            id,
                                            order.client_order_id.as_deref(),
                                        )
                                        .max(
                                            order
                                                .extra
                                                .as_ref()
                                                .and_then(|extra| extra.filled_in_placement_units)
                                                .unwrap_or_default(),
                                        ),
                                    );
                                }
                                Self::inherit_order_size_and_side(&mut row, order, native);
                                if order.kind == OrderType::Conditional {
                                    row.order_type = "trigger".into();
                                    if row.trigger_price.0 == 0.0 {
                                        row.trigger_price = Number(order.price);
                                    }
                                    if source.trigger_price_type.is_empty() {
                                        source
                                            .trigger_price_type
                                            .clone_from(&prior.trigger_price_type);
                                    }
                                    if source.order_price == 0.0 {
                                        source.order_price = prior.order_price;
                                    }
                                }
                                if !native && row.price.0 == 0.0 {
                                    row.price = Number(order.price);
                                }
                                if omitted_reduce_only {
                                    row.reduce_only = Some(crate::wire::Boolean(order.reduce_only));
                                }
                                if !native {
                                    if row.order_category.is_empty() {
                                        row.order_category = "normal".into();
                                    }
                                    if row.order_type.is_empty() {
                                        if order.time_in_force == Some(TimeInForce::PostOnly) {
                                            row.order_type = "post_only".into();
                                        } else if order.kind == OrderType::Market {
                                            row.order_type = "market".into();
                                        }
                                    }
                                }
                                if row.client_order_id.is_empty()
                                    && let Some(client_id) = &order.client_order_id
                                {
                                    row.client_order_id = client_id.clone().into();
                                }
                            }
                            if source.margin_mode.is_empty() {
                                source.margin_mode.clone_from(&prior.margin_mode);
                            }
                            if source.position_side.is_empty() {
                                source.position_side.clone_from(&prior.position_side);
                            }
                        }
                        if native {
                            source.linked_parent_caller = prior
                                .and_then(|(_, previous)| previous.linked_parent_caller.clone());
                            source.link_parent(
                                cx.store
                                    .order(&source.order_id)
                                    .filter(|parent| {
                                        cx.store
                                            .market(&parent.symbol)
                                            .is_some_and(|market| market.id == source.inst_id)
                                    })
                                    .map(|parent| parent.client_order_id.clone()),
                            );
                        }
                        if ordinary && row.size.is_none() && !terminal {
                            continue;
                        }
                        if terminal {
                            self.account.source_writes += 1;
                            source.observe_references(
                                prior.map(|(_, prior)| prior),
                                self.account.source_writes,
                            );
                            self.retain_terminal_amend_source(&source, None);
                        }
                        if native {
                            row.tp_trigger_price = Some(Number(source.tp));
                            row.sl_trigger_price = Some(Number(source.sl));
                        }
                        let mut orders = self.map_orders(cx, &row);
                        if native {
                            orders.retain(|order| {
                                cx.store.order(&order.id).is_none_or(|known| {
                                    known.symbol == order.symbol
                                        || (!terminal
                                            && matches!(
                                                known.status,
                                                OrderStatus::Closed | OrderStatus::Canceled
                                            ))
                                })
                            });
                        }
                        for order in &orders {
                            if let Some(previous) = cx.store.order(&order.id) {
                                self.account.adopt_execution_caller(previous, order);
                            }
                        }
                        if filled.is_some_and(|qty| qty.0 == 0.0)
                            && let Some(order) = orders.first()
                            && matches!(order.kind, OrderType::Limit | OrderType::Market)
                            && self
                                .account
                                .execution_baseline(&order_execution_key(order))
                                .is_none()
                        {
                            self.account.execution_progress(
                                &order_execution_key(order),
                                0.0,
                                Some(0.0),
                            );
                        }
                        if filled.is_some()
                            && matches!(row.state.as_ref(), "partially_filled" | "filled")
                            && !orders.is_empty()
                        {
                            self.execution(cx, &row, &orders[0], updated.0, created.0);
                        }
                        // A row sent before a proven edit keeps no price, size or source;
                        // only its fill progress, which never runs backwards, is taken.
                        let mapped = !orders.is_empty();
                        orders.retain(|order| {
                            if order.status != OrderStatus::Open
                                || !self
                                    .account
                                    .amend_fences
                                    .get(&order.id)
                                    .is_some_and(|fence| fence.predates(order))
                            {
                                return true;
                            }
                            let Some(existing) = cx.store.order(&order.id).cloned() else {
                                return false;
                            };
                            if order_execution_key(order) != order_execution_key(&existing)
                                || order.filled <= existing.filled
                            {
                                return false;
                            }
                            let filled_native = |o: &Order| {
                                o.extra.as_ref().and_then(|e| e.filled_in_placement_units)
                            };
                            let now = cx.now;
                            cx.store.update_order(&order.id, |stored| {
                                stored.filled = order.filled;
                                stored.remaining = clean(stored.amount - order.filled);
                                stored.last_update = now;
                                let extra = stored.extra.get_or_insert_with(OrderExtra::default);
                                if let (Some(left), Some(new), Some(old)) = (
                                    extra.remaining_native,
                                    filled_native(order),
                                    filled_native(&existing),
                                ) {
                                    extra.remaining_native = Some(clean(left - (new - old)));
                                }
                                extra.filled_in_placement_units = filled_native(order);
                            });
                            false
                        });
                        if mapped && orders.is_empty() {
                            continue;
                        }
                        if native && !terminal {
                            for (suffix, price) in
                                [("take_profit", tp_price), ("stop_loss", sl_price)]
                            {
                                if price.is_some_and(|price| price.0 == 0.0) {
                                    if known_native {
                                        self.clear_linked_protection_leg(cx, &source, suffix);
                                    }
                                    let id = format!("{}__{suffix}", source.tpsl_id);
                                    if self.account.sources.get(&id).is_some_and(|known| {
                                        known.same_native_order(&source)
                                            && cx.store.order(&id).is_none_or(|order| {
                                                row.client_order_id.is_empty()
                                                    || order.client_order_id.is_none()
                                                    || order.client_order_id.as_deref()
                                                        == Some(row.client_order_id.as_ref())
                                            })
                                            && (source.algo_id.is_empty()
                                                || known.algo_id.is_empty()
                                                || known.algo_id == source.algo_id)
                                    }) {
                                        self.account.amend_fences.remove(&id);
                                        self.account.sources.remove(&id);
                                        self.account.source_written.remove(&id);
                                        cx.store.remove_orders(&[&id]);
                                    }
                                }
                            }
                        }
                        for mut order in orders {
                            if matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled) {
                                if let Some(previous) = cx.store.order(&order.id) {
                                    self.retain_canceled_protection(previous, &order, &source);
                                }
                                self.account.amend_fences.remove(&order.id);
                                let first_terminal = !self.order_terminal(cx.store, &order);
                                self.account.remember_canceled_identity(
                                    &source.inst_id,
                                    terminal_family(&order),
                                    &order.id,
                                    order.client_order_id.as_deref(),
                                );
                                if let Some(previous) = self.account.sources.remove(&order.id) {
                                    self.retain_terminal_amend_source(&previous, Some(&order.id));
                                }
                                self.account.source_written.remove(&order.id);
                                // BloFin accepts a reduce-only order with nothing to reduce and then
                                // cancels it without a word. Say what happened, once, and claim no
                                // cause: not the user's cancel, provably unfilled, within seconds.
                                // Only a stored live order qualifies, so a frame replayed after the
                                // terminal set forgot its id finds it already cancelled and stays quiet.
                                let notice = first_terminal
                                    && order.reduce_only
                                    && row.state == "canceled"
                                    && row.cancel_source != "user_canceled"
                                    && filled.is_some_and(|qty| qty.0 == 0.0)
                                    && self.filled_native(
                                        &order.symbol,
                                        terminal_family(&order),
                                        &order.id,
                                        order.client_order_id.as_deref(),
                                    ) == 0.0
                                    && cx.store.order(&order.id).is_some_and(|existing| {
                                        existing.filled == 0.0
                                            && !matches!(
                                                existing.status,
                                                OrderStatus::Closed | OrderStatus::Canceled
                                            )
                                    })
                                    && created.0 > 0.0
                                    && updated.0 >= created.0
                                    && updated.0 - created.0 <= REDUCE_ONLY_NOTICE_WINDOW_MS;
                                if !cx
                                    .store
                                    .order(&order.id)
                                    .is_some_and(|existing| existing.status == OrderStatus::Closed)
                                {
                                    cx.store.set_order_status(&order.id, order.status);
                                }
                                if notice {
                                    let side = match order.side {
                                        OrderSide::Buy => "buy",
                                        OrderSide::Sell => "sell",
                                    };
                                    // The id keeps two such cancels from reading as one repeated message.
                                    let message = format!(
                                        "BloFin cancelled the reduce-only {side} {} order (ID {}) seconds \
                                         after accepting it. Reduce-only orders are cancelled when there is \
                                         no position to reduce.",
                                        order.symbol, order.id
                                    );
                                    cx.notice_error(
                                        Level::Error,
                                        code::ORDER_REJECTED,
                                        &VenueError::new(message).venue_message(row.state.as_ref()),
                                    );
                                }
                                continue;
                            }
                            if self.order_terminal(cx.store, &order) {
                                continue;
                            }
                            let stored = cx.store.order(&order.id);
                            let same_scope = stored.is_none_or(|existing| {
                                existing.symbol == order.symbol
                                    && terminal_family(existing) == terminal_family(&order)
                                    && existing.client_order_id == order.client_order_id
                            });
                            if same_scope
                                && (row.filled_size.0
                                    < self.filled_native(
                                        &order.symbol,
                                        terminal_family(&order),
                                        &order.id,
                                        order.client_order_id.as_deref(),
                                    )
                                    || stored.is_some_and(|existing| {
                                        matches!(
                                            existing.status,
                                            OrderStatus::Closed | OrderStatus::Canceled
                                        ) || order.filled < existing.filled
                                    }))
                            {
                                continue;
                            }
                            if matches!(order.kind, OrderType::Limit | OrderType::Market) {
                                // Only accepted, authenticated open rows admit liveness.
                                // A new-session creation proves a zero starting prefix;
                                // otherwise a missing quantity remains unknown.
                                if self
                                    .account
                                    .execution_baseline(&order_execution_key(&order))
                                    .is_none()
                                    && self
                                        .account
                                        .execution_order_is_new(cx, created.0, updated.0)
                                {
                                    self.account.execution_progress(
                                        &order_execution_key(&order),
                                        0.0,
                                        Some(0.0),
                                    );
                                }
                                self.account
                                    .observe_live_order(&order_execution_key(&order));
                            }
                            let mut source = source.clone();
                            let observation_seq = self.account.source_writes + 1;
                            source.observe_references(
                                self.account.sources.get(&order.id).filter(|_| {
                                    cx.store.order(&order.id).is_none_or(|prior| {
                                        prior.client_order_id.is_none()
                                            || order.client_order_id.is_none()
                                            || prior.client_order_id == order.client_order_id
                                    })
                                }),
                                observation_seq,
                            );
                            self.sync_private_protection_group(cx, &order, &mut source);
                            source.publish_references(&mut order);
                            self.account.amend_fences.remove(&order.id);
                            self.account.source_writes += 1;
                            self.account
                                .source_written
                                .insert(order.id.clone(), self.account.source_writes);
                            self.account.sources.insert(order.id.clone(), source);
                            cx.store.upsert_order(order);
                        }
                    }
                    if let Some(timer) = self.account.debounce.take() {
                        cx.clear_timer(timer);
                    }
                    self.account.debounce = Some(cx.set_timer(2_000.0));
                }
            }
            "positions" => {
                cx.store.invalidate_positions();
                self.account.positions_revision += 1;
                if let Ok(Data { data: rows }) =
                    serde_json::from_str::<Data<Vec<&serde_json::value::RawValue>>>(text)
                {
                    let mut positions = Vec::new();
                    let mut malformed = HashSet::new();
                    let mut used = 0.0;
                    let mut upnl = 0.0;
                    for raw in rows {
                        match serde_json::from_str::<PositionRow<'_>>(raw.get()) {
                            Ok(row) => {
                                // Account totals cover every native position, including
                                // instruments outside the tradable market catalog. Sum
                                // raw PnL before any per-market display rounding.
                                used += row.maintenance_margin.0;
                                upnl += row.unrealized_pnl.0;
                                if let Some(position) = self.map_position(cx, &row) {
                                    positions.push(position);
                                }
                            }
                            Err(_) => {
                                cx.notice(Level::Error, code::ROW_SKIPPED, "Malformed BloFin position row; retaining known position and balance totals");
                                #[derive(serde::Deserialize)]
                                struct Identity<'a> {
                                    #[serde(borrow, rename = "instId")]
                                    inst_id: Str<'a>,
                                }
                                let Ok(identity) = serde_json::from_str::<Identity<'_>>(raw.get())
                                else {
                                    // With no identity, any missing known position might be
                                    // the malformed row. Preserve this authoritative snapshot.
                                    return;
                                };
                                let Some(market) = cx.store.market_by_id(&identity.inst_id) else {
                                    return;
                                };
                                malformed.insert(market.symbol.clone());
                            }
                        }
                    }
                    // Preserve the complete affected symbol, including both hedge legs.
                    positions.retain(|position| !malformed.contains(&position.symbol));
                    positions.extend(
                        cx.store
                            .positions()
                            .iter()
                            .filter(|position| malformed.contains(&position.symbol))
                            .cloned(),
                    );

                    self.account.balance_revision += 1;
                    self.commit_positions(cx, positions);
                    if malformed.is_empty() {
                        let mut balance = cx.store.balance().clone();
                        balance.used = round_usd(used);
                        balance.upnl = round_usd(upnl);
                        cx.store.set_balance(balance);
                    }
                }
            }
            "account" => {
                if let Ok(Data { data: row }) = serde_json::from_str::<Data<AccountRow>>(text) {
                    self.account.balance_revision += 1;
                    let mut balance = cx.store.balance().clone();
                    let total = round_usd(row.total_equity.0);
                    balance.free = clean(total - balance.used);
                    balance.total = clean(total - balance.upnl);
                    cx.store.set_balance(balance);
                }
            }
            _ => {}
        }
    }
    pub(crate) fn clear_linked_protection_leg(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        native: &Source,
        suffix: &str,
    ) {
        let parent_id = &native.order_id;
        if Source::linked_to_other_caller(
            native.linked_parent_caller.as_ref(),
            cx.store.order(parent_id),
        ) {
            return;
        }
        let Some(parent) = self.account.sources.get_mut(parent_id).filter(|parent| {
            parent.inst_id == native.inst_id
                && parent.tpsl_id.is_empty()
                && parent.algo_id.is_empty()
        }) else {
            return;
        };
        parent.clear_protection(suffix == "stop_loss");
        parent.publish_stored_references(cx.store, parent_id);
        let synthetic = format!("{parent_id}__{suffix}");
        if !self.account.sources.get(&synthetic).is_some_and(|leg| {
            leg.inst_id == native.inst_id
                && leg.order_id == *parent_id
                && leg.tpsl_id.is_empty()
                && leg.algo_id.is_empty()
        }) {
            return;
        }
        self.account.amend_fences.remove(&synthetic);
        self.account.source_written.remove(&synthetic);
        self.account.sources.remove(&synthetic);
        cx.store.remove_orders(&[&synthetic]);
    }

    fn sync_private_protection_group(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        order: &Order,
        source: &mut Source,
    ) {
        let order_id = order.id.as_str();
        let native = !source.tpsl_id.is_empty();
        if !native && (source.order_id != order_id || !source.algo_id.is_empty()) {
            return;
        }
        for suffix in ["take_profit", "stop_loss"] {
            let group = if native {
                &source.tpsl_id
            } else {
                &source.order_id
            };
            let leg_id = format!("{group}__{suffix}");
            if leg_id == order_id {
                continue;
            }
            let Some(leg) = self.account.sources.get_mut(&leg_id) else {
                continue;
            };
            if leg.inst_id != source.inst_id
                || (native
                    && cx.store.order(&leg_id).is_some_and(|sibling| {
                        sibling.client_order_id.is_some()
                            && order.client_order_id.is_some()
                            && sibling.client_order_id != order.client_order_id
                    }))
                || leg.tpsl_id != source.tpsl_id
                || (!native && (leg.order_id != order_id || !leg.algo_id.is_empty()))
            {
                continue;
            }
            if !native
                && (if suffix == "take_profit" {
                    source.tp
                } else {
                    source.sl
                }) == 0.0
            {
                self.account.amend_fences.remove(&leg_id);
                self.account.sources.remove(&leg_id);
                self.account.source_written.remove(&leg_id);
                cx.store.remove_orders(&[&leg_id]);
                continue;
            }
            leg.absorb_newer_references(source);
            if native {
                source.absorb_newer_references(leg);
            } else {
                leg.tp = source.tp;
                leg.sl = source.sl;
            }
            leg.publish_stored_references(cx.store, &leg_id);
        }
    }

    fn execution(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        row: &OrderRow<'_>,
        order: &Order,
        updated: f64,
        created: f64,
    ) {
        let (session_started, reporting_started) =
            self.account.execution_marks(cx.now, cx.protocol_now());
        let id = if row.order_id.is_empty() {
            &row.ord_id
        } else {
            &row.order_id
        };
        let key = execution_key(
            &order.symbol,
            terminal_family(order),
            id,
            order.client_order_id.as_deref(),
        );
        let proven_live = self.account.execution_is_live(&key);
        let qty = row.filled_size.0;
        let value = qty * row.average_price.0;
        if qty > 0.0 && (row.average_price.0 <= 0.0 || !value.is_finite() || value <= 0.0) {
            if !proven_live && updated > 0.0 && updated < session_started {
                self.account.historical_execution_floor(&key, qty);
            } else {
                cx.notice(Level::Error, code::VALUATION_UNAVAILABLE, format!("BloFin execution price unavailable for order {id}: invalid cumulative quote value; retained proven execution baseline"));
            }
            return;
        }
        let contract = cx
            .store
            .market(&order.symbol)
            .and_then(|m| m.contract_size)
            .unwrap_or(1.0);
        let execution = Execution {
            key: key.clone(),
            caller: order.client_order_id.clone(),
            fill: Fill {
                id: None,
                order_id: id.to_string(),
                symbol: order.symbol.clone(),
                side: order.side,
                price: row.average_price.0,
                amount: clean(qty * contract),
            },
            qty,
            value,
            contract,
            updated,
            #[cfg(not(target_arch = "wasm32"))]
            triggered_by: if row.order_category.as_ref() == "normal" {
                [row.algo_id.to_string(), row.tpsl_id.to_string()]
            } else {
                Default::default()
            },
        };
        let session_order = self.account.execution_order_is_new(cx, created, updated);
        let known_prefix = self.account.execution_baseline(&key).is_some();
        if !(proven_live && known_prefix)
            && !session_order
            && (!self.account.orders_seeded || !known_prefix)
            && (proven_live || !(updated > 0.0 && updated < session_started))
        {
            if self.account.orders_seeded {
                // A delayed terminal row absent from the startup open-order census
                // cannot distinguish old fills from its unobserved startup suffix.
                self.seed_execution_prefix(cx, &key, qty, Some(execution.value));
                cx.notice(if updated == 0.0 || updated >= reporting_started {
                        Level::Error
                    } else {
                        Level::Warn
                    }, code::VALUATION_UNAVAILABLE,
                    format!("BloFin execution prefix unavailable for existing order {id}; cannot distinguish historical fills from live executions; refreshed cumulative baseline"),
                );
            } else {
                let prefix = self
                    .account
                    .startup_executions
                    .iter()
                    .filter(|queued| queued.key == key)
                    .fold(self.account.execution_baseline(&key), |prefix, queued| {
                        if matches!(
                            execution_prefix(prefix, queued.qty, Some(queued.value)),
                            Ok(true)
                        ) {
                            Some((queued.qty, Some(queued.value)))
                        } else {
                            prefix
                        }
                    });
                if let Err(error) = execution_prefix(prefix, qty, Some(execution.value)) {
                    cx.notice(Level::Error, code::VALUATION_UNAVAILABLE, format!("BloFin execution price unavailable for order {id}: {error}; retained proven execution baseline"));
                    return;
                }
                if self.account.startup_executions.len() == 500
                    && let Some(old) = self.account.startup_executions.pop_front()
                {
                    // Bound startup memory; an evicted observation becomes a quiet
                    // baseline, so later cumulative rows cannot replay its prefix.
                    let previous = self
                        .account
                        .execution_baseline(&old.key)
                        .map_or(0.0, |p| p.0);
                    if old.qty > previous {
                        self.seed_execution_prefix(cx, &old.key, old.qty, Some(old.value));
                    }
                }
                self.account.startup_executions.push_back(execution);
            }
            return;
        }
        self.emit_execution(cx, execution);
    }
    fn seed_startup_executions(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        rows: &[Order],
        sources: &HashMap<String, Source>,
    ) {
        for order in rows {
            if matches!(order.kind, OrderType::Limit | OrderType::Market)
                && let Some(source) = sources.get(&order.id)
                && self
                    .account
                    .execution_baseline(&order_execution_key(order))
                    .is_none()
            {
                let (qty, value) = source.execution_baseline;
                self.seed_execution_prefix(cx, &order_execution_key(order), qty, value);
            }
        }
        let mut pending = std::mem::take(&mut self.account.startup_executions);
        // The census's first caller adopts an untagged queued execution of the same order.
        for execution in pending
            .iter_mut()
            .filter(|execution| execution.caller.is_none())
        {
            if let Some(order) = rows.iter().find(|order| {
                order.client_order_id.is_some()
                    && matches!(order.kind, OrderType::Limit | OrderType::Market)
                    && execution.key == execution_key(&order.symbol, 0, &order.id, None)
            }) {
                execution.key = order_execution_key(order);
                execution.caller.clone_from(&order.client_order_id);
            }
        }
        let mut unknown = HashMap::<String, (f64, f64)>::new();
        for execution in &pending {
            if self.account.execution_baseline(&execution.key).is_none() {
                let previous = unknown
                    .get(&execution.key)
                    .map(|&(qty, value)| (qty, Some(value)));
                match execution_prefix(previous, execution.qty, Some(execution.value)) {
                    Ok(true) => { unknown.insert(execution.key.clone(), (execution.qty, execution.value)); }
                    Ok(false) => {}
                    Err(error) => cx.notice(Level::Error, code::VALUATION_UNAVAILABLE, format!("BloFin execution price unavailable for order {}: {error}; retained proven execution baseline", execution.fill.order_id)),
                }
            }
        }
        // An old order already terminal before the first census has no proven
        // historical prefix. Start reporting after its last startup observation.
        for (id, (qty, value)) in unknown {
            self.seed_execution_prefix(cx, &id, qty, Some(value));
        }
        self.account.orders_seeded = true;
        self.account.reporting_started = cx.protocol_now();
        self.account.reporting_started_at = cx.now;
        for execution in pending {
            if self.account.execution_baseline(&execution.key).is_none() {
                // The bounded tracker may have evicted a queued order while
                // seeding a large census. Never turn that eviction into a zero prefix.
                if let Some(source) = sources.get(&execution.fill.order_id).filter(|source| {
                    execution.key
                        == execution_key(
                            &execution.fill.symbol,
                            0,
                            &execution.fill.order_id,
                            execution.caller.as_deref(),
                        )
                        && cx
                            .store
                            .market(&execution.fill.symbol)
                            .is_some_and(|market| market.id == source.inst_id)
                }) {
                    let (qty, value) = source.execution_baseline;
                    self.seed_execution_prefix(cx, &execution.key, qty, value);
                } else {
                    self.seed_execution_prefix(
                        cx,
                        &execution.key,
                        execution.qty,
                        Some(execution.value),
                    );
                    continue;
                }
            }
            self.emit_execution(cx, execution);
        }
    }
    fn emit_execution(&mut self, cx: &mut Cx<'_, Pending>, execution: Execution) {
        let Execution {
            key,
            mut fill,
            qty,
            value,
            contract,
            updated,
            #[cfg(not(target_arch = "wasm32"))]
            triggered_by,
            ..
        } = execution;
        let previous = self
            .account
            .execution_baseline(&key)
            .unwrap_or((0.0, Some(0.0)));
        if qty <= previous.0 {
            if qty == previous.0 && previous.1.is_none() {
                self.account.execution_progress(&key, qty, Some(value));
            }
            return;
        }
        let (session_started, _) = self.account.execution_marks(cx.now, cx.protocol_now());
        let historical =
            !self.account.execution_is_live(&key) && updated > 0.0 && updated < session_started;
        // Missing historical quote value cannot prove the suffix price. This
        // observation supplies the quote baseline for subsequent live executions.
        let Some(previous_value) = previous.1 else {
            self.account.execution_progress(&key, qty, Some(value));
            if !historical {
                cx.notice(Level::Error, code::VALUATION_UNAVAILABLE, format!("BloFin execution price unavailable for order {}: missing cumulative quote baseline; cannot recover execution price; refreshed execution baseline", fill.order_id));
            }
            return;
        };
        if let Err(error) =
            execution_prefix(Some((previous.0, Some(previous_value))), qty, Some(value))
        {
            if historical {
                self.account.historical_execution_floor(&key, qty);
            } else {
                cx.notice(Level::Error, code::VALUATION_UNAVAILABLE, format!("BloFin execution price unavailable for order {}: {error}; retained proven execution baseline", fill.order_id));
            }
            return;
        }
        if historical {
            self.account.execution_progress(&key, qty, Some(value));
            return;
        }
        let prepared = Cursor::seed(previous.0, Some(previous_value))
            .and_then(|cursor| {
                cursor.prepare(
                    Report::Cumulative {
                        quantity: qty,
                        price: CumulativePrice::Value {
                            cumulative: Some(value),
                            fallback: None,
                        },
                    },
                    Arithmetic::DecimalCapped20,
                )
            })
            .and_then(|prepared| {
                prepared
                    .map(|prepared| {
                        prepared.scaled(contract, ExecutionRounding::ScaledSignificant15)
                    })
                    .transpose()
            });
        let Ok(Some(prepared)) = prepared else {
            cx.notice(Level::Error, code::VALUATION_UNAVAILABLE, format!("BloFin execution price unavailable for order {}: invalid incremental execution output; retained proven execution baseline", fill.order_id));
            return;
        };
        let next = prepared.next();
        self.account
            .execution_progress(&key, next.quantity(), next.value());
        // Provenance belongs to the bounded prefix, so it survives updates but
        // cannot outlive eviction or a replacement source's state.
        self.account.observe_live_order(&key);
        fill.price = prepared.price();
        fill.amount = prepared.amount();
        #[cfg(not(target_arch = "wasm32"))]
        let (symbol, order_id) = (fill.symbol.clone(), fill.order_id.clone());
        cx.fill(fill);
        #[cfg(not(target_arch = "wasm32"))]
        cx.order_triggered(&symbol, &order_id, triggered_by.iter().map(String::as_str));
    }
    pub(crate) fn account_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        if self.account.fresh_positions_timer == Some(timer) {
            self.account.fresh_positions_timer = None;
            if self.account.fresh_positions.owed(0) {
                self.refresh_account(cx);
            }
            return true;
        }
        if let Some(read) = self.account.startup.on_timer(timer) {
            self.read_setting(cx, read);
            return true;
        }
        if self.account.tick == Some(timer) {
            self.account.tick = None;
            if self.account.margin.is_some() && self.account.mode_loaded {
                self.refresh_account(cx);
                self.refresh_orders(cx, 1);
            }
            let not_before_ms = if self.account.auth_failures > 0 {
                // Only auth-failure retries spread; healthy ticks keep their cadence.
                cx.now
                    + cx.jittered(
                        Backoff::new(10_000.0, 3, 60_000.0).delay(self.account.auth_failures),
                    )
            } else {
                f64::NEG_INFINITY
            };
            self.account.tick = Some(cx.set_poll_timer_with_bounds(
                10_000.0,
                safe_cex_engine::PollTimerBounds {
                    not_before_ms,
                    ..Default::default()
                },
            ));
            return true;
        }
        if self.account.debounce == Some(timer) {
            self.account.debounce = None;
            self.refresh_orders(cx, 1);
            return true;
        }
        if self.account.retry.is_some_and(|(t, _)| t == timer) {
            let (_, attempt) = self.account.retry.take().unwrap();
            self.refresh_orders(cx, attempt);
            return true;
        }
        false
    }
}
pub(crate) fn clean(n: f64) -> f64 {
    num::significant15_scaled(n)
}
fn execution_prefix(
    previous: Option<(f64, Option<f64>)>,
    qty: f64,
    value: Option<f64>,
) -> Result<bool, &'static str> {
    let previous = previous
        .map(|(quantity, value)| Cursor::seed(quantity, value))
        .transpose()
        .map_err(|_| "invalid cumulative quote value")?;
    Cursor::prepare_prefix(previous, qty, value, Arithmetic::DecimalCapped20)
        .map(|next| next.is_some())
        .map_err(|error| match error {
            Rejection::InvalidQuantity | Rejection::InvalidValue => {
                "invalid cumulative quote value"
            }
            Rejection::Unpriced => "missing cumulative quote value",
            Rejection::ValueRegressed
            | Rejection::QuantityRegressed
            | Rejection::NonFiniteArithmetic => "nonpositive cumulative quote interval",
        })
}

/// A typed cause for a failing positions read: a refused key, a stale
/// signature, or a rate limit.
pub(crate) fn read_refusal(response: &Response<'_>, message: &str) -> Option<VenueError> {
    if let Some(error) = crate::wire::stale_timestamp(response.body) {
        return Some(error);
    }
    #[derive(Deserialize)]
    struct Code<'a> {
        #[serde(borrow)]
        code: Str<'a>,
    }
    let code = serde_json::from_str::<Code<'_>>(response.body).ok();
    let kind = code
        .as_ref()
        .and_then(|c| key_rejection(c.code.as_ref()))
        .or((response.status == 429).then_some(ErrorKind::RateLimited))?;
    Some(VenueError::new(message).kind(kind))
}

/// BloFin key refusals no retry can fix (docs "Error Codes", 1524xx); 152405,
/// 152407, 152410 (timestamp/nonce) and every other code stay transient.
fn key_rejection(code: &str) -> Option<ErrorKind> {
    match code {
        "152401" | "152408" | "152409" => Some(ErrorKind::AuthInvalid),
        "152402" => Some(ErrorKind::AuthExpired),
        "152406" => Some(ErrorKind::AuthPermission),
        _ => None,
    }
}

fn rejection(which: &str, code: &str, msg: &str, kind: ErrorKind) -> VenueError {
    let mut error = VenueError::new(format!("BloFin rejected the {which} ({code}): {msg}"))
        .kind(kind)
        .venue_code(code);
    if !msg.is_empty() {
        error = error.venue_message(msg);
    }
    error
}

impl Request {
    pub(crate) fn startup_sections(&self) -> safe_cex_engine::startup::Sections {
        use safe_cex_engine::startup::Sections as S;
        match self {
            Self::Balance { .. } => S::BALANCE.union(S::POSITIONS),
            Self::Positions { .. } => S::BALANCE.union(S::POSITIONS),
            Self::Orders { .. } => S::ORDERS,
            Self::Margin { .. } | Self::Mode { .. } => S::ACCOUNT,
        }
    }
}

#[test]
fn review_startup_prerequisite_has_a_section() {
    for read in [
        Request::Margin { revision: 0 },
        Request::Mode { revision: 0 },
    ] {
        assert_eq!(
            read.startup_sections(),
            safe_cex_engine::startup::Sections::ACCOUNT
        );
    }
}

#[cfg(test)]
mod native_source_tests {
    use super::*;

    #[test]
    fn matching_market_wins_over_the_other_leg_with_the_same_native_id() {
        for (foreign_leg, expected_leg) in [
            ("91__stop_loss", "91__take_profit"),
            ("91__take_profit", "91__stop_loss"),
        ] {
            let btc = Source {
                inst_id: "BTC-USDT".into(),
                tpsl_id: "91".into(),
                ..Source::default()
            };
            let eth = Source {
                inst_id: "ETH-USDT".into(),
                ..btc.clone()
            };
            let sources = HashMap::from([
                (foreign_leg.into(), eth),
                (expected_leg.into(), btc.clone()),
            ]);
            assert_eq!(
                Blofin::native_source(&sources, &btc).unwrap().0,
                expected_leg
            );
        }
    }
}
