//! Atomic private snapshots, protected from newer stream and command updates.
use super::*;
use safe_cex_engine::ControlFrame;
use safe_cex_engine::Level;
use safe_cex_engine::backoff::Backoff;
use safe_cex_engine::coverage::{RowReports, SnapshotBuilder};
use safe_cex_engine::credential_selection::{
    CredentialRole, CredentialUnavailable, PrimaryReason, SlotPolicy, Slots,
};
use safe_cex_engine::exchange_cancel::CancelReason;
use safe_cex_engine::execution::{
    Arithmetic, CumulativePrice, Cursor, ExecutionRounding, Prepared, Rejection, Report,
};
use safe_cex_engine::fresh_positions::FreshPositions;
use safe_cex_engine::log::code;
use safe_cex_engine::model::*;
use safe_cex_engine::refused_trigger::{TriggerRefusal, message};
use safe_cex_engine::selected_read::{
    AdmittedRead, BackgroundReadError, LocalRefusal, ReadPolicy, ReadRequest, ReadRole,
    SelectedRead,
};
use safe_cex_engine::startup::rate_limit_pause_ms;
use safe_cex_engine::{Fill, OrderSnapshotToken};
use serde::Deserialize;
use std::collections::{HashMap, HashSet, VecDeque};

mod balance;
mod venue_state;
use balance::Margin;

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
/// BloFin refuses an order by cancelling it within seconds of taking it, such as a reduce-only
/// order with nothing to reduce.
const CANCEL_NOTICE_WINDOW_MS: f64 = 5_000.0;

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
    /// BloFin's own flag. In one-way mode it alone says an order can only close; hedge mode ignores it.
    pub reduce_only: bool,
    pub order_id: String,
    pub tpsl_id: String,
    pub algo_id: String,
    pub trigger_price_type: String,
    pub order_price: f64,
    pub tp: f64,
    pub sl: f64,
    pub tp_type: String,
    pub sl_type: String,
    pub tp_order_price: f64,
    pub sl_order_price: f64,
    /// Whether the TP and SL types were carried over a row that omitted them: a carried type
    /// is never read-back proof, as master stored none there (TEAL-755).
    pub carried: [bool; 2],
    /// The attached TP and SL levels' native ids; empty where the source did not carry them.
    pub levels: [String; 2],
}
impl Source {
    /// Drops the leg of `kind` from a row that no longer has it.
    pub(crate) fn clear_leg(&mut self, kind: OrderType) {
        if kind == OrderType::TakeProfit {
            (self.tp, self.tp_order_price) = (0.0, 0.0);
            self.tp_type.clear();
            self.carried[0] = false;
        } else {
            (self.sl, self.sl_order_price) = (0.0, 0.0);
            self.sl_type.clear();
            self.carried[1] = false;
        }
    }
}
// BloFin reports cumulative quantities/value, not individual execution IDs.
// Keep early observations until the first complete REST census proves a prefix.
struct Execution {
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
    superseded: Vec<(f64, f64)>,
    after: (f64, f64),
}
impl AmendFence {
    fn reads(order: &Order, (price, amount): (f64, f64)) -> bool {
        near(order.price, price) && near(order.amount, amount)
    }
    fn predates(&self, order: &Order) -> bool {
        !self.holds(order) && self.superseded.iter().any(|&pair| Self::reads(order, pair))
    }
    fn holds(&self, order: &Order) -> bool {
        Self::reads(order, self.after)
    }
}
impl Account {
    /// A proven edit moved `id` from `before` to `after`; an earlier unreconciled
    /// edit's pairs stay superseded too, so its frames remain stale.
    pub(crate) fn fence_amend(&mut self, id: &str, before: (f64, f64), after: (f64, f64)) {
        let fence = self
            .amend_fences
            .entry(id.to_owned())
            .or_insert_with(|| AmendFence {
                superseded: Vec::new(),
                after,
            });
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
    baseline: Option<Cursor>,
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
    /// Several positions may share a side, and one stream message may hold only one of them.
    multi_position: bool,
    pub positions_revision: u64,
    balances: balance::Balances,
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
    /// The latest read asked for before the stream was lost or renewed. What changed in
    /// between reached neither, so reads up to it prove nothing.
    positions_gap: u32,
    pub(crate) fresh_positions: FreshPositions,
    fresh_positions_timer: Option<TimerId>,
    /// A position update was lost and no read since has replaced it.
    positions_lost: bool,
    lost_positions_timer: Option<TimerId>,
    /// Reads sent for lost updates since the last push that could be read.
    lost_positions_reads: u32,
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
    terminal: HashSet<String>,
    terminal_order: VecDeque<String>,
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
    fn execution_baseline(&self, id: &str) -> Option<Cursor> {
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
        if let Ok(Some(next)) = execution_prefix(self.execution_baseline(id), qty, value) {
            self.store_execution_prefix(id, next);
        }
    }
    fn historical_execution_floor(&mut self, id: &str, qty: f64, refused: bool) {
        let previous = self.execution_baseline(id).unwrap_or_default();
        if qty.is_finite() && qty > previous.quantity() {
            // Unpriceable pre-session quantity is history, never a live suffix.
            self.store_execution_prefix(id, previous.unpriced_at(qty, refused));
        }
    }
    fn store_execution_prefix(&mut self, id: &str, baseline: Cursor) {
        let live = self.execution_is_live(id);
        self.store_execution_record(
            id,
            ExecutionPrefix {
                baseline: Some(baseline),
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

    fn remember_terminal(&mut self, id: &str) {
        if self.terminal.insert(id.to_owned()) {
            self.terminal_order.push_back(id.to_owned());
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
    /// How an order a cancel found gone ended (`Venue::read_gone_order`).
    GoneOrder {
        token: u64,
        family: u8,
        id: String,
        /// The order asked about is a leg attached to `id`.
        attached: bool,
    },
    Margin {
        revision: u64,
    },
    Mode {
        revision: u64,
    },
    Positions {
        positions: SnapshotBuilder<String, Position>,
        margin: Margin,
        positions_revision: u64,
        balance_revisions: [u64; 2],
        failed: bool,
        read: u32,
        /// Owned rows on a market the catalogue does not list.
        unlisted: Vec<String>,
    },
    Balance {
        positions: SnapshotBuilder<String, Position>,
        margin: Margin,
        wallet: f64,
        positions_revision: u64,
        balance_revisions: [u64; 2],
        failed: bool,
        read: u32,
        unlisted: Vec<String>,
    },
    /// Whether the account is unified: such an account has no separate USDC account.
    Level,
    UsdcBalance {
        revision: u64,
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
    fn reads_usdc_account(&self) -> bool {
        matches!(self, Self::Level | Self::UsdcBalance { .. })
    }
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
        match execution_prefix(self.account.execution_baseline(id), qty, value) {
            Ok(Some(_)) => self.account.execution_progress(id, qty, value),
            Ok(None) => {}
            Err(error) => cx.notice(Level::Error, code::VALUATION_UNAVAILABLE, format!("BloFin execution price unavailable for order {id}: {error}; retained proven execution baseline")),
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
    pub(crate) fn remember_terminal(&mut self, id: &str) {
        self.account.remember_terminal(id);
    }
    pub(crate) fn filled_native(&self, id: &str) -> f64 {
        self.account
            .execution_baseline(id)
            .map_or(0.0, Cursor::quantity)
    }
    pub(crate) fn signed(&self) -> bool {
        !self.options.public_data_only && self.options.identities.primary.is_some()
    }
    /// One Background read per account leg, signed by the #2084 recipe; the
    /// native revision checks stay the join. A refused selection, admission or
    /// queue settles the leg through `account_failed` before any send.
    pub(crate) fn private_read(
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
        self.positions_stream_gap(cx);
        if self.account.margin.is_some() && self.account.mode_loaded {
            self.refresh_account(cx);
            self.refresh_usdc_account(cx, true);
            self.refresh_orders(cx, 1);
        }
    }
    /// The stream was lost or starts anew: only a read asked for from here proves the list whole.
    pub(super) fn positions_stream_gap(&mut self, cx: &mut Cx<'_, Pending>) {
        cx.store.invalidate_positions();
        self.account.positions_gap = self.account.positions_read;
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
        if cx.frame_fed()
            || self.account.account_busy
            || self.account.startup_rejected
            || !self.signed()
        {
            return;
        }
        self.account.account_busy = true;
        self.account.positions_read += 1;
        self.private_read(
            cx,
            "/api/v1/account/positions",
            Request::Positions {
                positions: SnapshotBuilder::default(),
                margin: Margin::default(),
                positions_revision: self.account.positions_revision,
                balance_revisions: self.account.balances.revisions(),
                failed: false,
                read: self.account.positions_read,
                unlisted: Vec::new(),
            },
            true,
        );
    }
    /// The USDC account, behind a check that this account has one of its own. Its stream keeps it
    /// current, so once read it is polled less often than USDT: reads share one limit per address.
    fn refresh_usdc_account(&mut self, cx: &mut Cx<'_, Pending>, now: bool) {
        if cx.frame_fed()
            || self.account.balances.reading
            || self.account.startup_rejected
            || !self.signed()
            || !(now || cx.now >= self.account.balances.due_at)
        {
            return;
        }
        self.account.balances.reading = true;
        self.account.balances.due_at = f64::NEG_INFINITY;
        self.private_read(cx, "/api/v1/account/config", Request::Level, false);
    }
    fn usdc_account_settled(&mut self, cx: &mut Cx<'_, Pending>) {
        self.account.balances.reading = false;
        self.account.balances.due_at = cx.now + balance::USDC_POLL_MS;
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
        } else if self.account.fresh_positions.owed(0) {
            self.arm_positions_reread(cx);
        }
    }
    /// The list speaks for every listed market it does not name as missing (TEAL-1258).
    fn positions_proven(cx: &Cx<'_, Pending>) -> bool {
        cx.store.positions_complete() || !cx.store.positions_complete_except().is_empty()
    }
    fn arm_positions_reread(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.fresh_positions_timer.is_none() {
            self.account.fresh_positions_timer = Some(cx.set_timer(FRESH_POSITIONS_RETRY_MS));
        }
    }
    /// The list proves nothing until a read sent after the lost update lands.
    fn lost_position_update(&mut self, cx: &mut Cx<'_, Pending>) {
        cx.store.invalidate_positions();
        self.account.positions_lost = true;
        self.read_lost_positions(cx);
    }
    fn read_lost_positions(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.positions_lost && self.account.lost_positions_timer.is_none() {
            // Up to the regular read's own pace: accounts on one address share its rate limit.
            let delay = Backoff::new(FRESH_POSITIONS_RETRY_MS, 5, 10_000.0)
                .delay(self.account.lost_positions_reads);
            self.account.lost_positions_timer = Some(cx.set_timer(delay));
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
        if cx.frame_fed()
            || self.account.orders_busy
            || self.account.startup_rejected
            || !self.signed()
        {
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
    fn reported_trigger(primary: &str, attached: Option<&str>) -> Option<StopTriggerType> {
        match if primary.is_empty() {
            attached.unwrap_or_default()
        } else {
            primary
        } {
            "last" => Some(StopTriggerType::LastPrice),
            "mark" => Some(StopTriggerType::MarkPrice),
            "index" => Some(StopTriggerType::IndexPrice),
            _ => None,
        }
    }

    pub(crate) fn map_orders(&self, cx: &Cx<'_, Pending>, o: &OrderRow<'_>) -> Vec<Order> {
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
        // BloFin sizes whole-position protection -1; it is listed at 0, as it is placed.
        let whole_position =
            o.size.0 == -1.0 && (o.order_type == "trigger" || !o.tpsl_id.is_empty());
        let amount = if whole_position {
            0.0
        } else {
            clean(o.size.0 * m.contract_size.unwrap_or(1.0))
        };
        let filled = clean(o.filled_size.0 * m.contract_size.unwrap_or(1.0));
        let status = match o.state.as_ref() {
            "filled" | "effective" => OrderStatus::Closed,
            "canceled" | "partially_canceled" | "order_failed" => OrderStatus::Canceled,
            _ => OrderStatus::Open,
        };
        // A TP/SL leg's source is only its per-leg field: a TP/SL row's generic
        // `triggerPriceType` read "last" for a mark stop (live, 2026-12-18).
        let attached = |sl| crate::wire::attached_leg(&o.attach_algo_orders, sl);
        let tp_trigger_type = Self::reported_trigger(
            &o.tp_trigger_price_type,
            attached(false).map(|leg| leg.tp_trigger_price_type.as_ref()),
        );
        let sl_trigger_type = Self::reported_trigger(
            &o.sl_trigger_price_type,
            attached(true).map(|leg| leg.sl_trigger_price_type.as_ref()),
        );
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
            reduce_only: o.reduce_only.0,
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
                remaining_native: Some(clean(o.size.0 - o.filled_size.0)),
                filled_in_placement_units: Some(o.filled_size.0),
                // BloFin's cancel names no cause, and positions cannot prove one (its
                // streams are unordered), so no reject reason is inferred.
                ..OrderExtra::default()
            }),
        };
        // Reduce-only triggers are Conditional too, keeping `reduce_only`; TP/SL
        // rows on this channel carry `tpslId` and orderType `conditional`.
        if o.order_type == "trigger" && !o.algo_id.is_empty() && o.trigger_price.0 > 0.0 {
            return vec![Order {
                id: o.algo_id.to_string(),
                kind: OrderType::Conditional,
                price: o.trigger_price.0,
                amount,
                close: whole_position.then_some(true),
                filled: 0.0,
                remaining: amount,
                time_in_force: None,
                extra: Some(OrderExtra {
                    tp_trigger_type,
                    sl_trigger_type,
                    ..base.extra.clone().unwrap_or_default()
                }),
                ..base
            }];
        }
        if !o.tpsl_id.is_empty() {
            // The filled entry's own leg, now the position's: named by its entry, but standalone. One that carries
            // an order id instead (undocumented) is that order's own: the position's only once that is gone.
            let named = |id: &str| (!matches!(id, "" | "0")).then(|| id.to_string());
            let source = named(&o.source_order_id);
            let standalone = source.is_some();
            let entry = source.or_else(|| named(&o.order_id));
            return [
                (OrderType::TakeProfit, o.tp_trigger_price.0, "take_profit"),
                (OrderType::StopLoss, o.sl_trigger_price.0, "stop_loss"),
            ]
            .into_iter()
            .filter(|(_, p, _)| *p > 0.0)
            .map(|(kind, price, suffix)| Order {
                id: format!("{}__{suffix}", o.tpsl_id),
                parent_id: entry.clone(),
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
                extra: Some(OrderExtra {
                    tp_trigger_type: (kind == OrderType::TakeProfit)
                        .then_some(tp_trigger_type)
                        .flatten(),
                    sl_trigger_type: (kind == OrderType::StopLoss)
                        .then_some(sl_trigger_type)
                        .flatten(),
                    stop_scope: standalone.then_some(StopScope::Standalone),
                    ..base.extra.clone().unwrap_or_default()
                }),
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
            extra: Some(OrderExtra {
                tp_trigger_type,
                sl_trigger_type,
                ..base.extra.unwrap_or_default()
            }),
            ..base
        }]
    }
    /// BloFin took this trigger order and refused it as it fired (TEAL-1504). Only `order_failed` proves
    /// that: a closing stop without a position ends as `canceled`, `system_canceled` (both recorded
    /// 2027-01-01). No field carries a reason.
    fn tell_order_failed(
        &self,
        cx: &mut Cx<'_, Pending>,
        row: &OrderRow<'_>,
        orders: &[Order],
        placed_id: &str,
    ) {
        let ended = |order: &Order| {
            self.account.terminal.contains(&order.id)
                || cx.store.order(&order.id).is_some_and(|stored| {
                    matches!(stored.status, OrderStatus::Closed | OrderStatus::Canceled)
                })
        };
        let trigger = |order: &Order| {
            matches!(
                order.kind,
                OrderType::StopLoss | OrderType::TakeProfit | OrderType::Conditional
            )
        };
        if !orders.iter().all(trigger) || orders.iter().all(ended) {
            return;
        }
        // Hosts know a TP/SL order by its own id, not by its legs'.
        let legs: Vec<Order> = (orders.iter().cloned())
            .map(|order| Order {
                id: placed_id.to_owned(),
                ..order
            })
            .collect();
        let closes = legs
            .iter()
            .all(|leg| match (row.position_side.as_ref(), leg.side) {
                ("long", side) => side == OrderSide::Sell,
                ("short", side) => side == OrderSide::Buy,
                _ => leg.reduce_only,
            });
        let fired = match row.actual_side.as_ref() {
            "sl" => Some(OrderType::StopLoss),
            "tp" => Some(OrderType::TakeProfit),
            _ => None,
        };
        let error = VenueError::new(message("BloFin", &legs, fired, closes))
            .venue_message(row.state.as_ref());
        cx.trigger_refused(&legs, fired, closes, TriggerRefusal::Other, &error);
    }
    /// A row that omits an unchanged leg's source keeps the one reported before (TEAL-755),
    /// read from that leg's own latest stored row; a genuinely untyped leg stays on BloFin's
    /// last. Its orders publish the kept source. Every write path normalises an unknown one.
    fn keep_omitted_sources(&self, orders: &mut [Order], source: &mut Source) {
        let [tp_carried, sl_carried] = &mut source.carried;
        for (leg, price, kind, carried) in [
            (
                OrderType::TakeProfit,
                source.tp,
                &mut source.tp_type,
                tp_carried,
            ),
            (
                OrderType::StopLoss,
                source.sl,
                &mut source.sl_type,
                sl_carried,
            ),
        ] {
            let prior = orders
                .iter()
                .filter(|order| {
                    order.kind == leg
                        || !matches!(order.kind, OrderType::TakeProfit | OrderType::StopLoss)
                })
                .find_map(|order| self.account.sources.get(&order.id));
            if let Some(prior) = prior {
                let (prior_price, prior_kind) = if leg == OrderType::TakeProfit {
                    (prior.tp, &prior.tp_type)
                } else {
                    (prior.sl, &prior.sl_type)
                };
                if kind.is_empty() && price > 0.0 && near(price, prior_price) {
                    kind.clone_from(prior_kind);
                    *carried = true;
                }
            }
        }
        let kept = |kind: &str| Self::reported_trigger(kind, None);
        for order in orders {
            let extra = order.extra.get_or_insert_with(OrderExtra::default);
            if order.kind != OrderType::StopLoss && extra.tp_trigger_type.is_none() {
                extra.tp_trigger_type = kept(&source.tp_type);
            }
            if order.kind != OrderType::TakeProfit && extra.sl_trigger_type.is_none() {
                extra.sl_trigger_type = kept(&source.sl_type);
            }
        }
    }
    pub(crate) fn source(o: &OrderRow<'_>) -> Source {
        let [(tp, tp_order_price, tp_type), (sl, sl_order_price, sl_type)] =
            [false, true].map(|sl| {
                crate::wire::attached_leg(&o.attach_algo_orders, sl).map_or((0.0, 0.0, ""), |a| {
                    if sl {
                        (
                            a.sl_trigger_price.0,
                            a.sl_order_price.0,
                            a.sl_trigger_price_type.as_ref(),
                        )
                    } else {
                        (
                            a.tp_trigger_price.0,
                            a.tp_order_price.0,
                            a.tp_trigger_price_type.as_ref(),
                        )
                    }
                })
            });
        Source {
            execution_baseline: (
                o.filled_size.0,
                (o.average_price.0 > 0.0 || o.filled_size.0 == 0.0)
                    .then_some(o.filled_size.0 * o.average_price.0),
            ),
            inst_id: o.inst_id.to_string(),
            margin_mode: o.margin_mode.to_string(),
            position_side: o.position_side.to_string(),
            reduce_only: o.reduce_only.0,
            order_id: o.order_id.to_string(),
            tpsl_id: o.tpsl_id.to_string(),
            algo_id: o.algo_id.to_string(),
            trigger_price_type: o.trigger_price_type.to_string(),
            order_price: o.order_price.0,
            tp: if o.tp_trigger_price.0 > 0.0 {
                o.tp_trigger_price.0
            } else {
                tp
            },
            sl: if o.sl_trigger_price.0 > 0.0 {
                o.sl_trigger_price.0
            } else {
                sl
            },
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
            tp_order_price: if o.tp_order_price.0 != 0.0 {
                o.tp_order_price.0
            } else {
                tp_order_price
            },
            sl_order_price: if o.sl_order_price.0 != 0.0 {
                o.sl_order_price.0
            } else {
                sl_order_price
            },
            carried: [false; 2],
            levels: [false, true].map(|sl| {
                crate::wire::attached_level(&o.attach_algo_orders, sl)
                    .unwrap_or_default()
                    .to_owned()
            }),
        }
    }
    pub(crate) fn map_position(
        &self,
        cx: &Cx<'_, Pending>,
        p: &PositionRow<'_>,
    ) -> Option<Position> {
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
    fn position_settings(&mut self, cx: &mut Cx<'_, Pending>, positions: &[Position]) {
        for p in positions {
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
    }
    fn commit_positions(&mut self, cx: &mut Cx<'_, Pending>, positions: Vec<Position>) {
        self.position_settings(cx, &positions);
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
                margin,
                failed,
                unlisted,
                ..
            } => match serde_json::from_str::<PositionRow<'_>>(item) {
                Ok(p) => {
                    self.account.position_skips.forget(p.inst_id.as_ref());
                    // Only a row the store cannot hold, and the list does not name as missing, ends
                    // the proof: any other says nothing against it until its read is committed.
                    if p.positions.0 != 0.0
                        && cx.store.market_by_id(&p.inst_id).is_none()
                        && !cx
                            .store
                            .positions_complete_except()
                            .iter()
                            .any(|name| **name == *p.inst_id)
                    {
                        cx.store.invalidate_positions();
                    }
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
                        margin.add(&p.inst_id, p.maintenance_margin.0, p.unrealized_pnl.0);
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
                        margin.add(&p.inst_id, p.maintenance_margin.0, position.unrealized_pnl);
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
                Ok(o) => {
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
                    let mut source = Self::source(&o);
                    let mut mapped = self.map_orders(cx, &o);
                    self.keep_omitted_sources(&mut mapped, &mut source);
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
                    if mapped.is_empty()
                        && working
                        && let Some(symbol) = market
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
                            rows.reject(Some(id));
                        }
                        self.account.census_unproven.push(symbol);
                        cx.notice(
                            Level::Warn,
                            code::ROW_SKIPPED,
                            format!("BloFin working order {last_cursor} maps to no supported order; its stored copies stay"),
                        );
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
        // These two neither start nor end the backoff the other private reads share.
        let usdc_account = request.reads_usdc_account();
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
            if usdc_account {
                if balance::refused(&response) {
                    self.account.balances.usdc_refused();
                }
            } else if response.body.contains("152401") || response.body.contains("152406") {
                self.account.auth_failures += 1;
            }
            self.account.read_error = read_refusal(&response, &e);
            self.account_failed(cx, request, &e);
            self.account.read_error = None;
            return;
        }
        if !usdc_account {
            self.account.auth_failures = 0;
        }
        match request {
            Request::GoneOrder {
                token,
                family,
                id,
                attached,
            } => {
                let end = crate::gone_order::order_end(response.body, family, &id, attached);
                cx.gone_order_read(token, end);
            }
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
                        self.account.multi_position = m.multi_position();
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
                    self.account.positions_lost = false;
                    // A rejected row cannot prove its position flat; keep the stored copy.
                    let positions =
                        positions.commit(cx.store.positions().iter().cloned(), |p| p.id.clone());
                    self.commit_positions(cx, positions);
                } else {
                    self.read_lost_positions(cx);
                }
                let error = VenueError::new("BloFin positions: a row could not be mapped");
                self.account.fresh_positions.failed(cx, 0, read, &error);
                self.read_fresh_positions_again(cx, read);
            }
            Request::Positions {
                positions,
                margin,
                positions_revision,
                balance_revisions,
                failed: false,
                read,
                unlisted,
            } => self.private_read(
                cx,
                "/api/v1/asset/balances?accountType=futures",
                Request::Balance {
                    positions,
                    margin,
                    wallet: 0.0,
                    positions_revision,
                    balance_revisions,
                    failed: false,
                    read,
                    unlisted,
                },
                true,
            ),
            Request::Balance {
                positions,
                margin,
                wallet,
                positions_revision,
                balance_revisions,
                failed: false,
                read,
                unlisted,
            } => {
                self.account.account_busy = false;
                if positions_revision == self.account.positions_revision {
                    self.account.positions_lost = false;
                    self.account.position_skips.clear();
                    self.commit_positions(cx, positions.commit([], |p| p.id.clone()));
                    if read > self.account.positions_gap {
                        cx.store.reconcile_positions_except(true, &unlisted);
                        self.account
                            .fresh_positions
                            .committed(cx, 0, read, &unlisted);
                    } else {
                        // Read whole, but too old to prove anything.
                        cx.store.reconcile_positions(false);
                        self.refresh_account(cx);
                    }
                } else if self.account.positions_lost {
                    self.read_lost_positions(cx);
                } else if !Self::positions_proven(cx) {
                    self.arm_positions_reread(cx);
                }
                self.read_fresh_positions_again(cx, read);
                self.account
                    .balances
                    .futures_read(wallet, margin, balance_revisions);
                self.account.balances.publish(cx);
            }
            Request::Level => match balance::unified(response.body) {
                Some(unified) => {
                    self.account.balances.set_unified(unified);
                    self.account.balances.publish(cx);
                    if unified {
                        self.usdc_account_settled(cx);
                    } else {
                        self.private_read(
                            cx,
                            "/api/v1/asset/balances?accountType=usdc_contract",
                            Request::UsdcBalance {
                                revision: self.account.balances.revisions()[balance::USDC],
                            },
                            // Whole, not streamed: a refusal has no list, and its code matters.
                            false,
                        );
                    }
                }
                None => self.account_failed(cx, Request::Level, "Unknown BloFin account level"),
            },
            Request::UsdcBalance { revision } => {
                let Ok(Data { data: rows }) =
                    serde_json::from_str::<Data<Vec<AssetRow>>>(response.body)
                else {
                    let error = "Malformed BloFin USDC account";
                    return self.account_failed(cx, Request::UsdcBalance { revision }, error);
                };
                let wallet = rows.iter().map(|row| row.balance.0).sum();
                self.account.balances.usdc_read(wallet, revision);
                self.account.balances.publish(cx);
                self.usdc_account_settled(cx);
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
                        if matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled) {
                            self.account.remember_terminal(&order.id);
                        }
                    }
                    rows.retain(|order| {
                        !self.account.terminal.contains(&order.id)
                            && (order
                                .extra
                                .as_ref()
                                .and_then(|extra| extra.filled_in_placement_units)
                                .unwrap_or(0.0)
                                >= self.filled_native(&order.id)
                                || current.iter().any(|existing| existing.id == order.id))
                    });
                    let retained: HashSet<_> = rows.iter().map(|order| order.id.clone()).collect();
                    sources.retain(|id, _| retained.contains(id));
                    for order in &mut rows {
                        if let Some(existing) = current
                            .iter()
                            .find(|existing| existing.id == order.id)
                            .filter(|existing| existing.filled > order.filled)
                        {
                            *order = existing.clone();
                            if let Some(source) = self.account.sources.get(&order.id) {
                                sources.insert(order.id.clone(), source.clone());
                            }
                        }
                    }
                    kept.retain(|order| !self.account.terminal.contains(&order.id));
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
                                    // Each leg keeps the source its entry reported (TEAL-755).
                                    tp_trigger_type: (kind == OrderType::TakeProfit)
                                        .then(|| order.extra.as_ref()?.tp_trigger_type)
                                        .flatten(),
                                    sl_trigger_type: (kind == OrderType::StopLoss)
                                        .then(|| order.extra.as_ref()?.sl_trigger_type)
                                        .flatten(),
                                    ..OrderExtra::default()
                                }),
                                ..order.clone()
                            });
                        }
                    }
                    extra.retain(|order| !self.account.terminal.contains(&order.id));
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
            self.refresh_usdc_account(cx, true);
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
            // Asked again at the next poll; until then the last known balance stands.
            Request::Level | Request::UsdcBalance { .. } => {
                self.account.balances.reading = false;
                if self.account.balances.usdc_missed() {
                    cx.notice(
                        Level::Warn,
                        code::REQUEST_FAILED,
                        "BloFin's USDC account could not be read, so its balance is not shown",
                    );
                }
                self.account.balances.publish(cx);
            }
            Request::GoneOrder { token, .. } => return cx.gone_order_read(token, None),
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
            #[derive(Deserialize)]
            struct Topic<'a> {
                #[serde(borrow)]
                arg: Channel<'a>,
            }
            #[derive(Deserialize)]
            struct Channel<'a> {
                channel: &'a str,
            }
            // The update is lost, so the list proves nothing until it is read again.
            if self.account.authenticated
                && serde_json::from_str::<Topic<'_>>(text)
                    .is_ok_and(|event| event.arg.channel == "positions")
            {
                self.account.positions_revision += 1;
                self.lost_position_update(cx);
            }
            return;
        };
        if message.event == "subscribe" && message.arg.channel == "orders-algo" {
            // Subscribed last, after `orders`.
            cx.order_stream_live();
        }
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
                        self.note_cut_entry(cx, &row);
                        let mut orders = self.map_orders(cx, &row);
                        // One TP/SL order is stored as one row per leg; hosts know it by its own id.
                        let placed_id = match orders.first() {
                            Some(order) if order.id.contains("__") => row.tpsl_id.to_string(),
                            Some(order) => order.id.clone(),
                            None => String::new(),
                        };
                        if orders.first().is_some_and(|order| {
                            order.status != OrderStatus::Canceled || order.filled > 0.0
                        }) {
                            cx.order_accepted(&placed_id);
                        }
                        if filled.is_some_and(|qty| qty.0 == 0.0)
                            && let Some(order) = orders.first()
                            && matches!(order.kind, OrderType::Limit | OrderType::Market)
                            && self.account.execution_baseline(&order.id).is_none()
                        {
                            self.account.execution_progress(&order.id, 0.0, Some(0.0));
                        }
                        if matches!(row.state.as_ref(), "partially_filled" | "filled")
                            && !orders.is_empty()
                        {
                            self.execution(cx, &row, &orders[0], updated.0, created.0);
                        }
                        let mut source = Self::source(&row);
                        self.keep_omitted_sources(&mut orders, &mut source);
                        // A frame sent before a leg's proven removal still shows it: the
                        // ended row stays ended, and the kept leg does not name it (TEAL-868).
                        for order in &orders {
                            if !row.tpsl_id.is_empty()
                                && order.status == OrderStatus::Open
                                && cx.store.order(&order.id).is_some_and(|ended| {
                                    ended.status == OrderStatus::Canceled
                                        && near(order.price, ended.price)
                                })
                            {
                                source.clear_leg(order.kind);
                            }
                        }
                        // A row sent before a proven edit keeps no price, size or source;
                        // only its fill progress, which never runs backwards, is taken.
                        if orders.iter().any(|order| {
                            order.status == OrderStatus::Open
                                && self
                                    .account
                                    .amend_fences
                                    .get(&order.id)
                                    .is_some_and(|fence| fence.predates(order))
                        }) {
                            let filled_native = |o: &Order| {
                                o.extra.as_ref().and_then(|e| e.filled_in_placement_units)
                            };
                            for order in &orders {
                                let Some(existing) = cx.store.order(&order.id).cloned() else {
                                    continue;
                                };
                                if order.filled <= existing.filled {
                                    continue;
                                }
                                let now = cx.now;
                                cx.store.update_order(&order.id, |stored| {
                                    stored.filled = order.filled;
                                    stored.remaining = clean(stored.amount - order.filled);
                                    stored.last_update = now;
                                    let extra =
                                        stored.extra.get_or_insert_with(OrderExtra::default);
                                    if let (Some(left), Some(new), Some(old)) = (
                                        extra.remaining_native,
                                        filled_native(order),
                                        filled_native(&existing),
                                    ) {
                                        extra.remaining_native = Some(clean(left - (new - old)));
                                    }
                                    extra.filled_in_placement_units = filled_native(order);
                                });
                            }
                            continue;
                        }
                        if row.state == "order_failed" {
                            self.tell_order_failed(cx, &row, &orders, &placed_id);
                        }
                        for mut order in orders {
                            if matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled) {
                                self.account.amend_fences.remove(&order.id);
                                let first_terminal = !self.account.terminal.contains(&order.id);
                                self.account.remember_terminal(&order.id);
                                // `effective`: it triggered, and may rest on under the same ID.
                                if row.state != "effective" {
                                    cx.order_ended(&order.id);
                                }
                                self.account.sources.remove(&order.id);
                                self.account.source_written.remove(&order.id);
                                // BloFin accepts a reduce-only order with nothing to reduce and then
                                // cancels it without a word. Say what happened, once, and claim no
                                // cause: not the user's cancel, provably unfilled, within seconds.
                                // Only a stored live order qualifies, so a frame replayed after the
                                // terminal set forgot its id finds it already cancelled and stays quiet.
                                let notice = first_terminal
                                    && row.state == "canceled"
                                    && row.cancel_source != "user_canceled"
                                    // Without a source, only a reduce-only cancel is BloFin's own.
                                    && (order.reduce_only || !row.cancel_source.is_empty())
                                    && filled.is_some_and(|qty| qty.0 == 0.0)
                                    && self.filled_native(&order.id) == 0.0
                                    && cx.store.order(&order.id).is_some_and(|existing| {
                                        existing.filled == 0.0
                                            && !matches!(
                                                existing.status,
                                                OrderStatus::Closed | OrderStatus::Canceled
                                            )
                                    })
                                    && created.0 > 0.0
                                    && updated.0 >= created.0
                                    && updated.0 - created.0 <= CANCEL_NOTICE_WINDOW_MS;
                                if !cx
                                    .store
                                    .order(&order.id)
                                    .is_some_and(|existing| existing.status == OrderStatus::Closed)
                                {
                                    let timed_whole_stop_cancel = first_terminal
                                        && matches!(
                                            row.state.as_ref(),
                                            "canceled" | "partially_canceled"
                                        )
                                        && matches!(row.size.0, 0.0 | -1.0)
                                        && matches!(row.side.as_ref(), "buy" | "sell")
                                        && order.kind == OrderType::StopLoss
                                        && row.order_id.is_empty()
                                        && !matches!(row.tpsl_id.as_ref(), "" | "0")
                                        && updated.0.is_finite()
                                        && updated.0 > 0.0;
                                    if timed_whole_stop_cancel {
                                        // Keep the venue time so replayed cancellations cannot clear a newer hold.
                                        if !cx.store.update_order(&order.id, |stored| {
                                            stored.status = order.status;
                                            stored.last_update = updated.0;
                                        }) {
                                            order.last_update = updated.0;
                                            cx.store.upsert_order(order);
                                            continue;
                                        }
                                    } else {
                                        cx.store.set_order_status(&order.id, order.status);
                                    }
                                }
                                if notice {
                                    let refused = order;
                                    let side = match refused.side {
                                        OrderSide::Buy => "buy",
                                        OrderSide::Sell => "sell",
                                    };
                                    // The id keeps two such cancels from reading as one repeated message.
                                    let cancelled = |kind: &str| {
                                        format!(
                                            "BloFin cancelled the {kind}{side} {} order (ID {placed_id})",
                                            refused.symbol
                                        )
                                    };
                                    let error = if refused.reduce_only {
                                        VenueError::new(format!(
                                            "{} seconds after accepting it. Reduce-only orders are \
                                             cancelled when there is no position to reduce.",
                                            cancelled("reduce-only ")
                                        ))
                                    } else if refused.time_in_force == Some(TimeInForce::PostOnly) {
                                        VenueError::post_only_refused(
                                            cancelled("post-only "),
                                            row.state.as_ref(),
                                        )
                                    } else {
                                        VenueError::new(format!(
                                            "{} without filling it.",
                                            cancelled("")
                                        ))
                                    };
                                    let reason = if refused.reduce_only {
                                        CancelReason::ReduceOnly
                                    } else {
                                        CancelReason::of(&error)
                                    };
                                    cx.exchange_cancelled(
                                        &Order {
                                            id: placed_id.clone(),
                                            ..refused
                                        },
                                        reason,
                                        &error.venue_message(row.state.as_ref()),
                                    );
                                }
                                continue;
                            }
                            if self.account.terminal.contains(&order.id) {
                                continue;
                            }
                            if row.filled_size.0 < self.filled_native(&order.id)
                                || cx.store.order(&order.id).is_some_and(|existing| {
                                    matches!(
                                        existing.status,
                                        OrderStatus::Closed | OrderStatus::Canceled
                                    ) || order.filled < existing.filled
                                })
                            {
                                continue;
                            }
                            if matches!(order.kind, OrderType::Limit | OrderType::Market) {
                                // Only accepted, authenticated open rows admit liveness.
                                // A new-session creation proves a zero starting prefix;
                                // otherwise a missing quantity remains unknown.
                                if self.account.execution_baseline(&order.id).is_none()
                                    && self
                                        .account
                                        .execution_order_is_new(cx, created.0, updated.0)
                                {
                                    self.account.execution_progress(&order.id, 0.0, Some(0.0));
                                }
                                self.account.observe_live_order(&order.id);
                            }
                            self.account.amend_fences.remove(&order.id);
                            self.account.source_writes += 1;
                            self.account
                                .source_written
                                .insert(order.id.clone(), self.account.source_writes);
                            self.account
                                .sources
                                .insert(order.id.clone(), source.clone());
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
                self.account.positions_revision += 1;
                // Measured: every push holds the whole list, though BloFin documents that only
                // for the first. So a push keeps a proven list proven and never proves one.
                let mut proven = Self::positions_proven(cx) && !self.account.multi_position;
                let missing = cx.store.positions_complete_except().to_vec();
                if let Ok(Data { data: rows }) =
                    serde_json::from_str::<Data<Vec<&serde_json::value::RawValue>>>(text)
                {
                    let mut positions = Vec::new();
                    let mut unlisted = HashSet::new();
                    let mut malformed = HashSet::new();
                    let mut margin = Margin::default();
                    for raw in rows {
                        match serde_json::from_str::<PositionRow<'_>>(raw.get()) {
                            Ok(row) => {
                                // Account totals cover every native position, including
                                // instruments outside the tradable market catalog. Sum
                                // raw PnL before any per-market display rounding.
                                margin.add(
                                    &row.inst_id,
                                    row.maintenance_margin.0,
                                    row.unrealized_pnl.0,
                                );
                                if let Some(position) = self.map_position(cx, &row) {
                                    positions.push(position);
                                } else if row.positions.0 != 0.0
                                    && cx.store.market_by_id(&row.inst_id).is_none()
                                {
                                    unlisted.insert(row.inst_id.to_string());
                                }
                            }
                            Err(_) => {
                                cx.notice(Level::Error, code::ROW_SKIPPED, "Malformed BloFin position row; retaining known position and balance totals");
                                self.lost_position_update(cx);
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
                    if malformed.is_empty() {
                        self.account.lost_positions_reads = 0;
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

                    proven &= malformed.is_empty();
                    let same = cx
                        .store
                        .positions()
                        .iter()
                        .all(|held| positions.iter().any(|p| p.id == held.id))
                        && missing.iter().all(|name| unlisted.contains(&**name))
                        && unlisted
                            .iter()
                            .all(|id| missing.iter().any(|name| **name == **id));
                    if proven && same {
                        // In place: replacing the table would end its proof.
                        self.position_settings(cx, &positions);
                        for position in positions {
                            cx.store.upsert_position(position);
                        }
                    } else {
                        self.commit_positions(cx, positions);
                    }
                    // No wallet balance here: a first read still out must load it (TEAL-1133).
                    let balance_read = self.account.balances.positions_heard();
                    if proven && !same {
                        // Closed or left out, or on a market not listed: only a read tells.
                        self.refresh_account(cx);
                    }
                    if !balance_read {
                        return;
                    }
                    if malformed.is_empty() {
                        self.account.balances.positions_pushed(margin);
                        self.account.balances.publish(cx);
                    }
                } else {
                    self.lost_position_update(cx);
                }
            }
            // Equity alone, without the margin in use: the first balance is the read's (TEAL-1133).
            channel @ ("account" | "usdc-account") => {
                if let Ok(Data { data: row }) = serde_json::from_str::<Data<AccountRow>>(text) {
                    let part = if channel == "account" {
                        balance::USDT
                    } else {
                        balance::USDC
                    };
                    self.account
                        .balances
                        .equity_pushed(part, row.total_equity.0);
                    self.account.balances.publish(cx);
                }
            }
            _ => {}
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
        let proven_live = self.account.execution_is_live(id);
        let qty = row.filled_size.0;
        let mut value = qty * row.average_price.0;
        let session_order = self.account.execution_order_is_new(cx, created, updated);
        let known_prefix = self.account.execution_baseline(id.as_ref()).is_some();
        if qty > 0.0 && (row.average_price.0 <= 0.0 || !value.is_finite() || value <= 0.0) {
            if !proven_live && updated > 0.0 && updated < session_started {
                self.account.historical_execution_floor(id, qty, false);
                return;
            }
            // Which part is new is provable without a price, so that part is still announced.
            if !session_order && !(known_prefix && (proven_live || self.account.orders_seeded)) {
                cx.notice(Level::Error, code::VALUATION_UNAVAILABLE, format!("BloFin execution price unavailable for order {id}: invalid cumulative quote value; retained proven execution baseline"));
                return;
            }
            value = 0.0;
        }
        let contract = cx
            .store
            .market(&order.symbol)
            .and_then(|m| m.contract_size)
            .unwrap_or(1.0);
        let execution = Execution {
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
        if !(proven_live && known_prefix)
            && !session_order
            && (!self.account.orders_seeded || !known_prefix)
            && (proven_live || !(updated > 0.0 && updated < session_started))
        {
            if self.account.orders_seeded {
                // A delayed terminal row absent from the startup open-order census
                // cannot distinguish old fills from its unobserved startup suffix.
                self.seed_execution_prefix(cx, id, qty, Some(execution.value));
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
                    .filter(|queued| queued.fill.order_id == id.as_ref())
                    .fold(
                        self.account.execution_baseline(id.as_ref()),
                        |prefix, queued| match execution_prefix(
                            prefix,
                            queued.qty,
                            Some(queued.value),
                        ) {
                            Ok(Some(next)) => Some(next),
                            _ => prefix,
                        },
                    );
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
                        .execution_baseline(&old.fill.order_id)
                        .map_or(0.0, Cursor::quantity);
                    if old.qty > previous {
                        self.seed_execution_prefix(
                            cx,
                            &old.fill.order_id,
                            old.qty,
                            Some(old.value),
                        );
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
                && self.account.execution_baseline(&order.id).is_none()
            {
                let (qty, value) = source.execution_baseline;
                self.seed_execution_prefix(cx, &order.id, qty, value);
            }
        }
        let pending = std::mem::take(&mut self.account.startup_executions);
        let mut unknown = HashMap::<String, (f64, f64)>::new();
        for execution in &pending {
            if self
                .account
                .execution_baseline(&execution.fill.order_id)
                .is_none()
            {
                let previous = unknown
                    .get(&execution.fill.order_id)
                    .and_then(|&(qty, value)| Cursor::seed(qty, Some(value)).ok());
                match execution_prefix(previous, execution.qty, Some(execution.value)) {
                    Ok(Some(_)) => { unknown.insert(execution.fill.order_id.clone(), (execution.qty, execution.value)); }
                    Ok(None) => {}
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
            if self
                .account
                .execution_baseline(&execution.fill.order_id)
                .is_none()
            {
                // The bounded tracker may have evicted a queued order while
                // seeding a large census. Never turn that eviction into a zero prefix.
                if let Some(source) = sources.get(&execution.fill.order_id) {
                    let (qty, value) = source.execution_baseline;
                    self.seed_execution_prefix(cx, &execution.fill.order_id, qty, value);
                } else {
                    self.seed_execution_prefix(
                        cx,
                        &execution.fill.order_id,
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
            mut fill,
            qty,
            value,
            contract,
            updated,
            #[cfg(not(target_arch = "wasm32"))]
            triggered_by,
        } = execution;
        let previous = self
            .account
            .execution_baseline(&fill.order_id)
            .unwrap_or_default();
        if qty <= previous.quantity() {
            // A repeat may state the value this quantity lacked, unless it was refused.
            if qty > 0.0 && qty == previous.quantity() && previous.value().is_none() {
                self.account
                    .execution_progress(&fill.order_id, qty, Some(value));
            }
            return;
        }
        let (session_started, _) = self.account.execution_marks(cx.now, cx.protocol_now());
        let historical = !self.account.execution_is_live(&fill.order_id)
            && updated > 0.0
            && updated < session_started;
        if historical {
            match execution_prefix(Some(previous), qty, Some(value)) {
                Ok(_) => self
                    .account
                    .execution_progress(&fill.order_id, qty, Some(value)),
                Err(_) => self
                    .account
                    .historical_execution_floor(&fill.order_id, qty, true),
            }
            return;
        }
        let scaled =
            |prepared: Prepared| prepared.scaled(contract, ExecutionRounding::ScaledSignificant15);
        let report = Report::Cumulative {
            quantity: qty,
            price: CumulativePrice::Value {
                cumulative: Some(value),
                fallback: None,
            },
        };
        let exact = previous
            .prepare(report, Arithmetic::DecimalCapped20)
            .and_then(|prepared| prepared.ok_or(Rejection::Unpriced))
            .and_then(scaled);
        let average = Some(fill.price);
        let prepared = exact.or_else(|_| {
            previous
                .announce(qty, average, Arithmetic::DecimalCapped20)
                .and_then(scaled)
        });
        let Ok(prepared) = prepared else {
            cx.notice(Level::Error, code::VALUATION_UNAVAILABLE, format!("BloFin execution price unavailable for order {}: invalid incremental execution output; retained proven execution baseline", fill.order_id));
            return;
        };
        if prepared.price() <= 0.0 {
            let cause = if value > 0.0 {
                "the order's average does not say what this part of it cost"
            } else {
                "no average was sent"
            };
            cx.notice(Level::Error, code::VALUATION_UNAVAILABLE, format!("BloFin execution price unavailable for order {}: {cause}; announced without a price", fill.order_id));
        }
        self.account
            .store_execution_prefix(&fill.order_id, prepared.next());
        // Provenance belongs to the bounded prefix, so it survives updates but
        // cannot outlive eviction or a replacement source's state.
        self.account.observe_live_order(&fill.order_id);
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
            if self.account.fresh_positions.owed(0) || !Self::positions_proven(cx) {
                self.refresh_account(cx);
            }
            return true;
        }
        if self.account.lost_positions_timer == Some(timer) {
            self.account.lost_positions_timer = None;
            if self.account.positions_lost && !self.account.account_busy {
                self.account.lost_positions_reads += 1;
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
                self.refresh_usdc_account(cx, false);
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
    previous: Option<Cursor>,
    qty: f64,
    value: Option<f64>,
) -> Result<Option<Cursor>, &'static str> {
    Cursor::prepare_prefix(previous, qty, value, Arithmetic::DecimalCapped20).map_err(|error| {
        match error {
            Rejection::InvalidQuantity | Rejection::InvalidValue => {
                "invalid cumulative quote value"
            }
            Rejection::Unpriced => "missing cumulative quote value",
            Rejection::ValueRegressed
            | Rejection::QuantityRegressed
            | Rejection::NonFiniteArithmetic => "nonpositive cumulative quote interval",
        }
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
            Self::Level | Self::UsdcBalance { .. } => S::BALANCE,
            Self::Positions { .. } => S::BALANCE.union(S::POSITIONS),
            Self::Orders { .. } => S::ORDERS,
            Self::Margin { .. } | Self::Mode { .. } => S::ACCOUNT,
            Self::GoneOrder { .. } => S::NONE,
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
