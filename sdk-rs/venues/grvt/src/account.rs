//! Session authentication, private streams and atomic REST reconciliation.
use crate::wire::{Number, Str, Text};
use crate::{Grvt, Job, Pending};
use safe_cex_engine::ControlFrame;
use safe_cex_engine::Level;
use safe_cex_engine::coverage::{RowReports, SnapshotBuilder};
use safe_cex_engine::fresh_positions::{self, FreshPositions};
use safe_cex_engine::json::{self, ArrayAt};
use safe_cex_engine::log::code;
use safe_cex_engine::model::{
    Balance, CurrencyBalance, MarginType, Order, OrderSide, OrderStatus, OrderType, Position,
    PositionMode, PositionSide, StopTriggerType, TimeInForce,
};
use safe_cex_engine::request_context::Operation;
use safe_cex_engine::socket::{Config, Supervisor, Tick as SocketTick};
use safe_cex_engine::store::Store;
use safe_cex_engine::{Cx, Fill, Response, SocketChannel, SocketId, TimerId, Venue, VenueError};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

/// GRVT 1008: the request IP is not in the API key's whitelist.
const IP_NOT_WHITELISTED: &str = "GRVT IP is not whitelisted. Please re-add your API key and whitelist every Tealstreet IP listed in the API key form.";

const AUTH: &str = "/auth/api_key/login";
const SUMMARY: &str = "/lite/v1/aggregated_account_summary";
const POSITIONS: &str = "/lite/v1/positions";
const ORDERS: &str = "/lite/v1/open_orders";
const FIRST_SUMMARY_RETRY_MS: f64 = 5_000.;
/// The retry of a list that failed, or was asked for before the stream gap it must cover.
const RELIST_MS: f64 = 5_000.0;
const LEVERAGE: &str = "/lite/v1/get_all_initial_leverage";
const BUILDERS: &str = "/full/v1/get_authorized_builders";
const RECENT_LIMIT: usize = 1000;
/// Retained cascade evidence is pruned of what no order holds past this, and
/// past twice its size after the last prune; it is never dropped by count.
const PRUNE_FLOOR: usize = 1_024;
/// An ID's own report and one blank on the other side agree; a third report
/// naming it has a different counterpart, so the reports contradict each other.
const REPORTS_PER_ID: usize = 2;
pub(crate) const BUILDER_MAINNET: &str = "0xee8f3559f298fffa79b8253437969d15b5dccff3";
pub(crate) const BUILDER_TESTNET: &str = "0xb0108ae4c07218ce320e5e22dd911a01c2042162";

/// One row of a positions read.
pub(crate) enum PositionRead {
    Kept(PositionRecord),
    /// Its instrument is outside the catalogue.
    Unlisted(String),
    /// It did not map: the list proves nothing for whoever asked.
    Unreadable,
}
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BuilderState {
    #[default]
    Unknown,
    Checking,
    Unauthorized,
    CapTooLow(u32),
    Authorized,
}
pub(crate) struct Session {
    pub cookie: String,
    pub account_id: String,
}
pub(crate) struct OrderProgress {
    pub native_id: Option<String>,
    pub created_ns: u64,
    pub updated_ns: u64,
    pub filled: f64,
    pub amount: f64,
    pub status: OrderStatus,
}
#[derive(Default)]
pub(crate) struct Account {
    pub session: Option<Session>,
    pub generation: u64,
    pub trading_account_id: Option<String>,
    pub builder: BuilderState,
    pub native_ids: HashMap<String, String>,
    pub orders_revision: u64,
    pub positions_revision: u64,
    /// Numbers every positions read, so `readPositions` can name one it may trust.
    positions_read: u32,
    pub(crate) fresh_positions: FreshPositions,
    pub settings_revision: u64,
    pub execution_revision: u64,
    progress: HashMap<String, OrderProgress>,
    pub socket: Option<SocketId>,
    started: bool,
    /// Engine session owning API-key logins. Not repeat-safe: a login that
    /// does not succeed retires it, so a reissue is a new generation and the
    /// engine drops late answers to the abandoned one.
    login_session: Option<safe_cex_engine::request_context::Session>,
    login_pending: bool,
    waiting: Vec<Pending>,
    summary_pending: bool,
    orders_pending: bool,
    positions_pending: bool,
    orders_again: bool,
    positions_again: bool,
    leverage_pending: bool,
    authenticated: bool,
    authentication_failed: bool,
    refresh_attempts: u8,
    healthy_since: Option<f64>,
    last_received: f64,
    ping_sent: bool,
    pong_ping: Option<(TimerId, SocketId, u64)>,
    request_id: u32,
    supervisor: Supervisor,
    tick: Option<TimerId>,
    login_retry: Option<TimerId>,
    builder_retry: Option<TimerId>,
    builder_attempt: u8,
    pub builder_error: Option<VenueError>,
    orders_timer: Option<TimerId>,
    positions_timer: Option<TimerId>,
    fills: HashSet<String>,
    fill_queue: VecDeque<String>,
    /// Executions an entry-cancel cascade may act on, read before any gate
    /// (TEAL-183), oldest first and one per identity pair. Kept while the session
    /// can still name their order or its legs, so neither a gate nor fill-dedup
    /// eviction erases an entry's execution. Past `REPORTS_PER_ID` naming one ID
    /// the oldest of those goes, and IDs no kept report names join `doubted`.
    entry_fills: Vec<crate::trading::cascade::Evidence>,
    entry_fills_bound: usize,
    /// IDs of known orders whose retained execution was dropped for contradicting
    /// reports, with its GRVT time: a cascade on one can't rule its fill out,
    /// whatever a census says. Each stays until a retained report names it again
    /// or nothing holds it (`holder`), which `lose`s it.
    doubted: HashMap<String, u64>,
    doubted_bound: usize,
    /// The native ID GRVT last reported for each possible entry, by client ID,
    /// from every source: a placement's answer, an order frame, and each census
    /// row as it arrives, whether that census commits, is stale or fails. Kept
    /// while `holder` holds the entry or its legs, never by count, so a report
    /// naming only that native ID still names the entry. A new lifecycle removes it.
    associations: HashMap<String, String>,
    associations_bound: usize,
    /// Client and native IDs GRVT reported that the session hasn't committed
    /// yet, so no prune meanwhile may forget them: the rows the census in flight
    /// has listed (cleared as each census ends), and the identity whose
    /// association is being recorded, which its frame commits next.
    staged: HashSet<String>,
    /// The latest GRVT time of evidence dropped while nothing held its order,
    /// and how many times that happened: an entry associated only afterwards
    /// can't rule its fill out unless created later (`associate`).
    dropped_through: u64,
    drops: u64,
    /// The running cascade's own evidence, which no prune or gate touches.
    pub(crate) watch: Option<crate::trading::cascade::Watch>,
    /// Why execution reports may be missing that no order census has read since;
    /// a cascade starting meanwhile can't rule a fill out.
    missed: Option<&'static str>,
    /// Counts misses, so only a census issued after the last one clears it.
    misses: u64,
    /// The miss count when the in-flight census was issued on a live stream:
    /// its success clears that miss. One census is in flight at a time.
    census_covers: Option<u64>,
    terminal: HashMap<String, (u64, Option<String>)>,
    terminal_queue: VecDeque<String>,
    identity_queue: VecDeque<String>,
    position_times: HashMap<String, u64>,
    order_times: HashMap<String, u64>,
    order_created: HashMap<String, u64>,
    sequences: HashMap<(String, String), u64>,
    first_sequence: HashMap<(String, String), u64>,
    placement_created: HashMap<String, u64>,
    /// Placements in flight, with `drops` when each was sent.
    pending_placements: HashMap<String, u64>,
    prior_lifecycle: HashMap<String, (u64, Option<String>)>,
    /// Lifecycles (native id, creation ns) whose cancel GRVT acknowledged while an
    /// execution was pending (TEAL-278): a census tombstone never drops their frames.
    acked_cancels: HashMap<String, (Option<String>, Option<u64>)>,
    /// `position:`/`order:`/`coin:` + identity (empty when unreadable) of skips already logged.
    skip_logged: RowReports<String>,
}
impl Account {
    pub(crate) fn cancel_acknowledged(
        &mut self,
        client: &str,
        native: Option<String>,
        created_ns: Option<u64>,
    ) {
        self.acked_cancels
            .insert(client.to_owned(), (native, created_ns));
    }
    pub(crate) fn cancellation_evidence(&self) -> HashMap<String, (Option<String>, Option<u64>)> {
        self.order_created
            .keys()
            .map(|id| {
                (
                    id.clone(),
                    (self.native_ids.get(id).cloned(), self.order_created(id)),
                )
            })
            .collect()
    }
    /// A cascade starts with every retained entry execution, in doubt unless the
    /// private stream is live and missed nothing since a census; a command
    /// without one ends any watch.
    pub(crate) fn watch_cascade(&mut self, scope: Option<crate::trading::cascade::Scope>) {
        let doubt = if self.authenticated {
            self.missed
        } else {
            Some(crate::trading::cascade::OFFLINE)
        };
        self.watch = scope.map(|scope| {
            crate::trading::cascade::Watch::new(
                self.entry_fills.clone(),
                self.doubted.keys().cloned(),
                scope,
                doubt,
            )
        });
    }
    /// The one way an execution report reaches the cascade: private frames
    /// before any gate, account census rows and the cascade's own reads.
    pub(crate) fn sighted(&mut self, store: &Store, sighting: Sighting) {
        match sighting {
            Sighting::Execution(evidence) => {
                if let Some(watch) = &mut self.watch {
                    watch.observe(&evidence);
                }
                self.record_entry_fill(store, evidence);
            }
            Sighting::Contradicting(evidence) => {
                if let Some(watch) = &mut self.watch {
                    watch.observe_native(&evidence);
                }
                let native = evidence.native.as_str();
                let names_entry = store.order(native).is_some()
                    || store.lost_order(native).is_some()
                    || self.native_ids.iter().any(|(id, known)| {
                        known == native && crate::trading::cascade::entry_fill(id)
                    })
                    || self.associations.values().any(|known| known == native);
                if names_entry {
                    self.record_entry_fill(store, evidence);
                }
            }
            Sighting::Unreadable => self.miss(crate::trading::cascade::UNREADABLE),
            Sighting::Nothing => {}
        }
    }
    /// Execution reports were, or may have been, lost: GRVT never replays them,
    /// so later cascades doubt until a census on the live stream clears it.
    fn miss(&mut self, reason: &'static str) {
        self.missed.get_or_insert(reason);
        self.misses += 1;
        if let Some(watch) = &mut self.watch {
            watch.doubt(reason);
        }
    }
    fn unauthenticate(&mut self) {
        self.authenticated = false;
        self.miss(crate::trading::cascade::BLIND);
    }
    fn record_entry_fill(&mut self, store: &Store, evidence: crate::trading::cascade::Evidence) {
        // A retained report speaks for the IDs it names again.
        self.doubted.remove(&evidence.client);
        self.doubted.remove(&evidence.native);
        if let Some(kept) = self
            .entry_fills
            .iter_mut()
            .find(|kept| kept.client == evidence.client && kept.native == evidence.native)
        {
            kept.proven |= evidence.proven;
            kept.at = kept.at.max(evidence.at);
            return;
        }
        let ids = [evidence.client.clone(), evidence.native.clone()];
        self.entry_fills.push(evidence);
        for id in ids.iter().filter(|id| !id.is_empty()) {
            let names =
                |kept: &crate::trading::cascade::Evidence| kept.client == *id || kept.native == *id;
            if self.entry_fills.iter().filter(|kept| names(kept)).count() > REPORTS_PER_ID {
                let oldest = self.entry_fills.iter().position(names).expect("counted");
                let dropped = self.entry_fills.remove(oldest);
                self.doubt_dropped(store, dropped);
            }
        }
        self.bound_evidence(store);
    }
    /// A report dropped for contradicting ones may have been the only one naming
    /// an order a cascade can still act on; doubt scoped to its IDs stands in.
    /// One nothing holds is lost.
    fn doubt_dropped(&mut self, store: &Store, dropped: crate::trading::cascade::Evidence) {
        let kept = &self.entry_fills;
        let unnamed =
            |id: &str| !id.is_empty() && !kept.iter().any(|k| k.client == id || k.native == id);
        let held = holder(&self.native_ids, &self.associations, &self.staged, store);
        let mut lost = false;
        let mut doubt = Vec::new();
        if unnamed(&dropped.client) {
            if crate::trading::cascade::names_held(&dropped.client, &held) {
                doubt.push(dropped.client.clone());
            } else {
                lost = true;
            }
        }
        let native = &dropped.native;
        if unnamed(native) {
            if held(native) {
                doubt.extend(
                    self.native_ids
                        .iter()
                        .chain(&self.associations)
                        .filter(|(_, known)| *known == native)
                        .map(|(id, _)| id.clone()),
                );
                doubt.push(native.clone());
            } else {
                lost = true;
            }
        }
        drop(held);
        self.doubt_ids(doubt, dropped.at);
        if lost {
            self.lose(store, dropped.at);
        }
    }
    /// Doubts `ids` as of `at`, in the running cascade too: it decides on
    /// doubt raised while it runs, not only on what stood at its start.
    fn doubt_ids(&mut self, ids: impl IntoIterator<Item = String>, at: u64) {
        for id in ids {
            if let Some(watch) = &mut self.watch {
                watch.doubt_id(&id);
            }
            self.doubted.insert(id, at);
        }
    }
    /// Evidence was dropped while nothing held its order. No association
    /// nothing holds survives it, so an entry associated again checks its
    /// creation against it (`associate`).
    fn lose(&mut self, store: &Store, at: u64) {
        self.dropped_through = self.dropped_through.max(at);
        self.drops += 1;
        self.prune_associations(store);
    }
    fn prune_associations(&mut self, store: &Store) {
        let held = holder(&self.native_ids, &self.associations, &self.staged, store);
        let unheld: Vec<String> = self
            .associations
            .keys()
            .filter(|client| !crate::trading::cascade::names_held(client, &held))
            .cloned()
            .collect();
        drop(held);
        for client in unheld {
            self.associations.remove(&client);
        }
        self.associations_bound = 2 * self.associations.len();
    }
    fn bound_evidence(&mut self, store: &Store) {
        if self.entry_fills.len() > self.entry_fills_bound.max(PRUNE_FLOOR)
            || self.doubted.len() > self.doubted_bound.max(PRUNE_FLOOR)
            || self.associations.len() > self.associations_bound.max(PRUNE_FLOOR)
        {
            self.prune(store);
        }
    }
    /// Drops retained reports, doubt and associations over IDs nothing holds
    /// (`holder`): no cascade can act on that lifecycle. Dropped evidence is
    /// `lose`t, never forgotten.
    fn prune(&mut self, store: &Store) {
        let held = holder(&self.native_ids, &self.associations, &self.staged, store);
        let mut lost: Option<u64> = None;
        self.entry_fills.retain(
            |crate::trading::cascade::Evidence {
                 client, native, at, ..
             }| {
                let keep = crate::trading::cascade::names_held(client, &held)
                    || (!native.is_empty() && held(native));
                if !keep {
                    lost = Some(lost.unwrap_or(0).max(*at));
                }
                keep
            },
        );
        self.doubted.retain(|id, at| {
            let keep = crate::trading::cascade::names_held(id, &held);
            if !keep {
                lost = Some(lost.unwrap_or(0).max(*at));
            }
            keep
        });
        drop(held);
        match lost {
            Some(at) => self.lose(store, at),
            None => self.prune_associations(store),
        }
        self.entry_fills_bound = 2 * self.entry_fills.len();
        self.doubted_bound = 2 * self.doubted.len();
    }
    /// Associates a possible entry with the native ID GRVT reported for it. A
    /// new association whose entry existed when evidence was last lost (created
    /// by then, or placed before it) can't rule that fill out, so it is doubted.
    fn associate(&mut self, store: &Store, client: &str, native: &str, since: Since) {
        if client == native
            || !crate::trading::cascade::entry_fill(client)
            || self
                .associations
                .get(client)
                .is_some_and(|known| known == native)
        {
            return;
        }
        if self.lost_since(since) {
            let ids = [client.to_owned(), native.to_owned()];
            self.doubt_ids(ids, self.dropped_through);
        }
        self.associations
            .insert(client.to_owned(), native.to_owned());
        // Its frame or placement installs the order only after this returns:
        // the identity stays held through this call's own prune.
        let staged = [client, native].map(|id| self.staged.insert(id.to_owned()));
        self.bound_evidence(store);
        for (id, staged) in [client, native].into_iter().zip(staged) {
            if staged {
                self.staged.remove(id);
            }
        }
    }
    fn lost_since(&self, since: Since) -> bool {
        match since {
            Since::Created(created) => {
                self.drops > 0 && (created == 0 || created <= self.dropped_through)
            }
            Since::Sent(drops) => self.drops != drops,
        }
    }
    /// A cascade's read-back named `native` for `client`, created at `created`:
    /// unless already associated, evidence lost meanwhile may have been its fill.
    pub(crate) fn lost_for(&self, client: &str, native: &str, created: u64) -> bool {
        self.associations.get(client).map(String::as_str) != Some(native)
            && self.lost_since(Since::Created(created))
    }
    fn map_native(&mut self, store: &Store, client: &str, native: &str, since: Since) {
        self.associate(store, client, native, since);
        self.native_ids.insert(client.to_owned(), native.to_owned());
    }
    /// A new lifecycle: no mapping or association of the last one speaks for it.
    fn unmap_native(&mut self, client: &str) {
        self.associations.remove(client);
        self.native_ids.remove(client);
    }
    /// Forgets the oldest identities past `RECENT_LIMIT`; a possible entry's
    /// association outlives its mapping while anything holds it.
    fn trim_identities(&mut self) {
        while self.identity_queue.len() > RECENT_LIMIT {
            let Some(id) = self.identity_queue.pop_front() else {
                break;
            };
            self.native_ids.remove(&id);
            self.progress.remove(&id);
            self.order_times.remove(&id);
            self.order_created.remove(&id);
            self.placement_created.remove(&id);
            self.pending_placements.remove(&id);
            self.prior_lifecycle.remove(&id);
        }
    }
    /// The native ID GRVT last reported for a possible entry.
    pub(crate) fn associated_native(&self, client: &str) -> Option<&str> {
        self.associations.get(client).map(String::as_str)
    }
    pub(crate) fn order_progress(&self, client: &str) -> Option<&OrderProgress> {
        self.progress.get(client)
    }
    pub(crate) fn order_created(&self, client: &str) -> Option<u64> {
        self.order_created
            .get(client)
            .copied()
            .filter(|time| *time > 0)
    }
    pub(crate) fn record_identity(
        &mut self,
        store: &Store,
        client: &str,
        native: Option<&str>,
        created_at: f64,
    ) {
        let created = nanos("", created_at);
        if native.is_some()
            && self
                .placement_created
                .get(client)
                .is_some_and(|previous| *previous != created)
        {
            return;
        }
        if native.is_none() {
            let prior_created = self.order_created.get(client).copied().unwrap_or(0);
            let prior_native = self.native_ids.get(client).cloned().or_else(|| {
                self.terminal
                    .get(client)
                    .and_then(|(_, native)| native.clone())
            });
            if prior_created > 0 || prior_native.is_some() {
                self.prior_lifecycle
                    .insert(client.to_owned(), (prior_created, prior_native));
            }
            self.terminal.remove(client);
            self.terminal_queue.retain(|id| id != client);
            self.acked_cancels.remove(client);
            self.unmap_native(client);
            self.progress.remove(client);
            self.order_times.remove(client);
            self.order_created.remove(client);
            self.identity_queue.retain(|id| id != client);
            self.placement_created.insert(client.to_owned(), created);
            self.pending_placements
                .insert(client.to_owned(), self.drops);
        }
        if !self.order_times.contains_key(client) {
            self.identity_queue.push_back(client.to_owned());
        }
        self.order_created.entry(client.to_owned()).or_insert(0);
        self.order_times.entry(client.to_owned()).or_insert(0);
        if let Some(native) = native {
            // Answered before any frame or census: it was placed when sent.
            let since = self
                .pending_placements
                .get(client)
                .map_or(Since::Created(0), |drops| Since::Sent(*drops));
            self.map_native(store, client, native, since);
        }
        self.trim_identities();
    }
}
/// When a possible entry may first have existed, against lost evidence.
#[derive(Clone, Copy)]
enum Since {
    /// GRVT's creation time; 0 when unknown.
    Created(u64),
    /// This session sent it when `drops` stood here.
    Sent(u64),
}
/// Logs a skipped row once per `key` until it maps again; polls would otherwise repeat it.
fn log_skip(
    cx: &mut Cx<'_, Pending>,
    logged: &mut RowReports<String>,
    key: String,
    level: Level,
    message: String,
) {
    logged.report(cx, key, level, message);
}
/// A rejected row with no stored copy kept is an error: it commits as absent.
fn skip_level(stored: bool) -> Level {
    if stored { Level::Warn } else { Level::Error }
}
/// Re-arms the skip logs of `prefix`: all of them after a clean read, else those `ids` mapped.
fn rearm_skips<'a>(
    logged: &mut RowReports<String>,
    prefix: &str,
    clean: bool,
    ids: impl IntoIterator<Item = &'a str>,
) {
    logged.rearm_namespace(prefix, clean, ids);
}
impl Account {
    pub(crate) fn new() -> Self {
        Self {
            supervisor: Supervisor::new(Config {
                auth_timeout_ms: Some(15_000.),
                idle_timeout_ms: 90_000.,
                ping_interval_ms: Some(15_000.),
                ..Config::default()
            }),
            ..Self::default()
        }
    }
}
pub(crate) enum Request {
    Login,
    Summary,
    Positions {
        revision: u64,
        issued_at: f64,
        rows: Vec<PositionRead>,
        /// Rejections only; accepted rows are pushed once the response passes its fence.
        positions: SnapshotBuilder<String, Position>,
    },
    Orders {
        revision: u64,
        issued_at: f64,
        rows: Vec<DecodedOrder>,
        /// Rejections by stored (canonical client) id; accepted rows are pushed on response.
        orders: SnapshotBuilder<String, Order>,
    },
    Leverage {
        revision: u64,
        command: Option<(u32, String)>,
        rows: Vec<Leverage>,
        failed: bool,
    },
    Builders {
        found: Option<BuilderState>,
        failed: bool,
    },
}
impl Request {
    pub(crate) fn array_at(&self) -> Option<ArrayAt> {
        match self {
            Self::Positions { .. }
            | Self::Orders { .. }
            | Self::Leverage { .. }
            | Self::Builders { .. } => {
                Some(ArrayAt::Envelope(&[&["r"], &["result"], &["results"]]))
            }
            _ => None,
        }
    }
    pub(crate) fn reset(&mut self) {
        match self {
            Self::Positions {
                rows, positions, ..
            } => {
                rows.clear();
                *positions = SnapshotBuilder::default();
            }
            Self::Orders { rows, orders, .. } => {
                rows.clear();
                *orders = SnapshotBuilder::default();
            }
            Self::Leverage { rows, failed, .. } => {
                rows.clear();
                *failed = false;
            }
            Self::Builders { found, failed } => {
                *found = None;
                *failed = false;
            }
            _ => {}
        }
    }
}
#[derive(Deserialize)]
struct LoginBody<'a> {
    #[serde(borrow, default)]
    sub_account_id: Text<'a>,
}
#[derive(Deserialize)]
struct SummaryEnvelope<'a> {
    #[serde(borrow, rename = "r", alias = "result")]
    result: Summary<'a>,
}
#[derive(Deserialize)]
struct Summary<'a> {
    #[serde(rename = "te", alias = "total_equity")]
    equity: Number,
    #[serde(rename = "ts2", alias = "total_sub_account_available_balance", default)]
    available: Option<Number>,
    #[serde(rename = "tu", alias = "total_upnl", default)]
    upnl: Option<Number>,
    #[serde(borrow, rename = "sas", alias = "sub_account_summaries", default)]
    subaccounts: Vec<Subaccount<'a>>,
    #[serde(borrow, rename = "sb", alias = "spot_balances", default)]
    spot_balances: Option<&'a RawValue>,
}
#[derive(Deserialize)]
struct SpotCurrency<'a> {
    #[serde(borrow, rename = "c", alias = "currency")]
    currency: Text<'a>,
}
#[derive(Deserialize)]
struct SpotBalance<'a> {
    #[serde(borrow, rename = "c", alias = "currency")]
    currency: Text<'a>,
    #[serde(rename = "b", alias = "balance")]
    balance: Number,
}
impl Summary<'_> {
    /// Spot rows are summed per currency and parsed apart from the summary, so a bad row never
    /// costs the aggregate; its currency keeps the stored coin rather than a partial sum, and
    /// one without a currency keeps every stored coin that no summed row replaces. `None` (unreadable list)
    /// keeps the previous coins.
    fn currencies(
        &self,
        cx: &mut Cx<'_, Pending>,
        logged: &mut RowReports<String>,
    ) -> Option<Vec<CurrencyBalance>> {
        let mut totals = BTreeMap::<String, f64>::new();
        let mut coins = SnapshotBuilder::default();
        let mut rejected = HashSet::new();
        if let Some(raw) = self.spot_balances.filter(|raw| raw.get() != "null") {
            json::each::<&RawValue>(raw.get(), |item| {
                match serde_json::from_str::<SpotBalance>(item.get()) {
                    Ok(row) if !row.currency.is_empty() => {
                        *totals.entry(row.currency.to_string()).or_default() += row.balance.0;
                    }
                    _ => {
                        let currency = serde_json::from_str::<SpotCurrency>(item.get())
                            .ok()
                            .map(|row| row.currency.to_string())
                            .filter(|currency| !currency.is_empty());
                        let message = match &currency {
                            Some(c) => format!("Skipped malformed GRVT spot balance row {c}"),
                            None => {
                                "Skipped malformed GRVT spot balance row without a currency".into()
                            }
                        };
                        let key = format!("coin:{}", currency.as_deref().unwrap_or_default());
                        log_skip(cx, logged, key, Level::Warn, message);
                        rejected.extend(currency.clone());
                        coins.reject(currency);
                    }
                }
            })
            .ok()?;
        }
        rearm_skips(
            logged,
            "coin:",
            coins.rejected() == 0,
            totals.keys().map(String::as_str),
        );
        for (currency, total) in totals {
            if !rejected.contains(&currency) {
                coins.push(CurrencyBalance {
                    currency,
                    balance: Balance {
                        total,
                        free: total,
                        used: 0.,
                        upnl: 0.,
                    },
                });
            }
        }
        let current = cx.store.currency_balances().unwrap_or_default().to_vec();
        Some(coins.commit(current, |c| c.currency.clone()))
    }
}
#[derive(Deserialize)]
struct Subaccount<'a> {
    #[serde(borrow, rename = "si", alias = "sub_account_id")]
    id: Text<'a>,
}
#[derive(Deserialize)]
struct PositionWire<'a> {
    #[serde(borrow, rename = "i", alias = "instrument")]
    instrument: Str<'a>,
    #[serde(rename = "s", alias = "size")]
    size: Number,
    #[serde(rename = "ep", alias = "entry_price", default)]
    entry: Option<Number>,
    #[serde(rename = "n", alias = "notional", default)]
    notional: Option<Number>,
    #[serde(rename = "up", alias = "unrealized_pnl", default)]
    upnl: Option<Number>,
    #[serde(rename = "rp", alias = "realized_pnl", default)]
    realized: Option<Number>,
    #[serde(rename = "l", alias = "leverage", default)]
    leverage: Option<Number>,
    #[serde(
        rename = "el",
        alias = "est_liquidation_price",
        alias = "liquidation_price",
        alias = "lp",
        default
    )]
    liquidation: Option<Number>,
    #[serde(
        borrow,
        rename = "et",
        alias = "event_time",
        alias = "ut",
        alias = "update_time",
        default
    )]
    update_time: Text<'a>,
    #[serde(borrow, rename = "mt", alias = "margin_type", default)]
    margin: Option<Str<'a>>,
}
#[derive(Deserialize)]
struct LeverageWire<'a> {
    #[serde(borrow, rename = "i", alias = "instrument")]
    instrument: Str<'a>,
    #[serde(rename = "l", alias = "leverage")]
    leverage: Number,
    #[serde(rename = "ml", alias = "min_leverage", default)]
    min: Option<Number>,
    #[serde(rename = "ml1", alias = "max_leverage", default)]
    max: Option<Number>,
    #[serde(borrow, rename = "mt", alias = "margin_type", default)]
    margin: Option<Str<'a>>,
}
pub(crate) struct Leverage {
    symbol: String,
    value: f64,
    min: Option<f64>,
    max: Option<f64>,
    margin: Option<MarginType>,
}
#[derive(Deserialize)]
struct BuilderWire<'a> {
    #[serde(borrow, rename = "ba", alias = "builder_account_id")]
    address: Str<'a>,
    #[serde(
        rename = "mfr",
        alias = "max_futures_fee_rate",
        alias = "max_fee_rate",
        default,
        deserialize_with = "lenient_cap"
    )]
    cap: Option<f64>,
}
/// An unreadable cap (null, "", text) reads as absent, which TS treats as authorized.
fn lenient_cap<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Cap {
        Number(Number),
        Ignored(serde::de::IgnoredAny),
    }
    Ok(match Cap::deserialize(d)? {
        Cap::Number(n) => Some(n.0),
        Cap::Ignored(_) => None,
    })
}
#[derive(Deserialize)]
struct RowInstrument<'a> {
    #[serde(borrow, rename = "i", alias = "instrument")]
    instrument: Str<'a>,
}
#[derive(Deserialize)]
struct RowIdentity<'a> {
    #[serde(borrow, rename = "oi", alias = "order_id", default)]
    id: Text<'a>,
    #[serde(borrow, rename = "m", alias = "metadata", default)]
    metadata: Option<RowClient<'a>>,
}
/// The client id, else the native id, of an order row that failed to map; empty when unreadable.
fn order_label(item: &str) -> String {
    serde_json::from_str::<RowIdentity<'_>>(item)
        .ok()
        .map(|row| {
            let client = row.metadata.map(|m| m.client_id).unwrap_or_default();
            if client.is_empty() {
                row.id.to_string()
            } else {
                client.to_string()
            }
        })
        .unwrap_or_default()
}
#[derive(Deserialize)]
struct RowClient<'a> {
    #[serde(borrow, rename = "co", alias = "client_order_id", default)]
    client_id: Text<'a>,
}
#[derive(Deserialize)]
struct OrderWire<'a> {
    #[serde(borrow, rename = "oi", alias = "order_id", default)]
    id: Text<'a>,
    #[serde(rename = "im", alias = "is_market", default)]
    market: bool,
    #[serde(rename = "ro", alias = "reduce_only", default)]
    reduce_only: bool,
    #[serde(rename = "po", alias = "post_only", default)]
    post_only: bool,
    #[serde(borrow, rename = "ti", alias = "time_in_force", default)]
    tif: Str<'a>,
    #[serde(borrow, rename = "l", alias = "legs")]
    legs: Vec<Leg<'a>>,
    #[serde(borrow, rename = "m", alias = "metadata", default)]
    metadata: Option<Metadata<'a>>,
    #[serde(borrow, rename = "s1", alias = "state")]
    state: OrderState<'a>,
}
#[derive(Deserialize)]
struct Leg<'a> {
    #[serde(borrow, rename = "i", alias = "instrument")]
    instrument: Str<'a>,
    #[serde(rename = "s", alias = "size")]
    size: Number,
    #[serde(rename = "lp", alias = "limit_price", default)]
    price: Number,
    #[serde(rename = "ib", alias = "is_buying_asset")]
    buying: bool,
}
#[derive(Default, Deserialize)]
struct Metadata<'a> {
    #[serde(borrow, rename = "co", alias = "client_order_id", default)]
    client_id: Text<'a>,
    #[serde(borrow, rename = "ct", alias = "create_time", default)]
    create_time: Text<'a>,
    #[serde(borrow, rename = "t", alias = "trigger", default)]
    trigger: Option<Trigger<'a>>,
}
#[derive(Deserialize)]
struct Trigger<'a> {
    #[serde(borrow, rename = "tt", alias = "trigger_type")]
    kind: Str<'a>,
    #[serde(borrow, rename = "t", alias = "tpsl")]
    tpsl: TriggerDetails<'a>,
}
#[derive(Deserialize)]
struct TriggerDetails<'a> {
    #[serde(rename = "tp", alias = "trigger_price")]
    price: Number,
    #[serde(borrow, rename = "tb", alias = "trigger_by")]
    by: Str<'a>,
    #[serde(rename = "cp", alias = "close_position", default)]
    close: Option<bool>,
}
#[derive(Deserialize)]
struct OrderState<'a> {
    #[serde(borrow, rename = "s", alias = "status")]
    status: Str<'a>,
    #[serde(rename = "ts", alias = "traded_size")]
    traded: Vec<Number>,
    #[serde(borrow, rename = "ut", alias = "update_time", default)]
    update_time: Text<'a>,
}
pub(crate) struct DecodedOrder {
    pub order: Order,
    pub native_id: Option<String>,
    pub updated_ns: u64,
    pub created_ns: u64,
}
pub(crate) struct PositionRecord {
    position: Position,
    time: u64,
}
fn market<'a>(store: &'a Store, instrument: &str) -> Option<&'a safe_cex_engine::model::Market> {
    store
        .market_by_id(instrument)
        .or_else(|| store.market(&instrument.to_ascii_uppercase()))
}
fn timestamp(text: &str, fallback: f64) -> f64 {
    text.parse::<u64>()
        .ok()
        .map_or(fallback, |n| (n / 1_000_000) as f64)
}
fn nanos(text: &str, fallback: f64) -> u64 {
    text.parse::<u64>()
        .unwrap_or_else(|_| (fallback.max(0.) as u64).saturating_mul(1_000_000))
}
fn margin_type(text: Option<&str>) -> Result<Option<MarginType>, String> {
    match text {
        Some("CROSS") => Ok(Some(MarginType::Cross)),
        Some("ISOLATED") => Ok(Some(MarginType::Isolated)),
        None => Ok(None),
        _ => Err("Unknown GRVT margin type".into()),
    }
}
pub(crate) fn decode_order(text: &str, store: &Store, now: f64) -> Result<DecodedOrder, String> {
    let wire: OrderWire<'_> = serde_json::from_str(text).map_err(|_| "Invalid GRVT order")?;
    if wire.legs.len() != 1 || wire.state.traded.len() != 1 {
        return Err("Unsupported GRVT multi-leg order".into());
    }
    let leg = &wire.legs[0];
    let market = market(store, &leg.instrument)
        .ok_or_else(|| format!("Unknown GRVT order instrument {}", leg.instrument))?;
    let metadata = wire.metadata.unwrap_or_default();
    let native_id = (!wire.id.is_empty() && !matches!(&*wire.id, "0x00" | "0x0" | "0"))
        .then(|| wire.id.to_string());
    let client_id = (!metadata.client_id.is_empty() && &*metadata.client_id != "0")
        .then(|| metadata.client_id.to_string());
    let id = client_id
        .clone()
        .or_else(|| native_id.clone())
        .ok_or("GRVT order has no identity")?;
    let status = match &*wire.state.status {
        "OPEN" | "PENDING" => OrderStatus::Open,
        "FILLED" => OrderStatus::Closed,
        "CANCELLED" | "REJECTED" => OrderStatus::Canceled,
        _ => return Err("Unknown GRVT order status".into()),
    };
    let filled = wire.state.traded[0].0;
    if leg.size.0 <= 0. || filled < 0. || filled > leg.size.0 || leg.price.0 < 0. {
        return Err("Invalid GRVT order amounts".into());
    }
    let tif = match (&*wire.tif, wire.post_only) {
        ("GOOD_TILL_TIME", true) => Some(TimeInForce::PostOnly),
        ("GOOD_TILL_TIME", false) => Some(TimeInForce::GoodTillCancel),
        ("IMMEDIATE_OR_CANCEL", false) => Some(TimeInForce::ImmediateOrCancel),
        ("FILL_OR_KILL", false) => Some(TimeInForce::FillOrKill),
        _ => None,
    };
    let mut kind = if wire.market {
        OrderType::Market
    } else {
        OrderType::Limit
    };
    let mut price = leg.price.0;
    let mut trigger_type = None;
    let mut close = None;
    if let Some(trigger) = metadata.trigger {
        kind = match &*trigger.kind {
            "STOP_LOSS" => OrderType::StopLoss,
            "TAKE_PROFIT" => OrderType::TakeProfit,
            _ => return Err("Unknown GRVT trigger".into()),
        };
        if trigger.tpsl.price.0 <= 0. {
            return Err("Invalid GRVT trigger price".into());
        }
        price = trigger.tpsl.price.0;
        trigger_type = match &*trigger.tpsl.by {
            "LAST" => Some(StopTriggerType::LastPrice),
            "MARK" => Some(StopTriggerType::MarkPrice),
            "INDEX" => Some(StopTriggerType::IndexPrice),
            _ => None,
        };
        close = trigger.tpsl.close;
    }
    Ok(DecodedOrder {
        native_id,
        created_ns: metadata.create_time.parse().unwrap_or(0),
        updated_ns: wire
            .state
            .update_time
            .parse::<u64>()
            .unwrap_or_else(|_| nanos(&metadata.create_time, now)),
        order: Order {
            id,
            parent_id: None,
            status,
            symbol: market.symbol.clone(),
            kind,
            side: if leg.buying {
                OrderSide::Buy
            } else {
                OrderSide::Sell
            },
            price,
            amount: leg.size.0,
            filled,
            remaining: (leg.size.0 - filled).max(0.),
            reduce_only: wire.reduce_only,
            close,
            client_order_id: client_id,
            time_in_force: tif,
            last_update: timestamp(
                &wire.state.update_time,
                timestamp(&metadata.create_time, now),
            ),
            trigger_type,
            take_profit: None,
            stop_loss: None,
            extra: None,
        },
    })
}

fn position(text: &str, store: &Store, now: f64, census: bool) -> Result<PositionRecord, String> {
    let wire: PositionWire<'_> = serde_json::from_str(text).map_err(|_| "Invalid GRVT position")?;
    let market = market(store, &wire.instrument)
        .ok_or_else(|| format!("Unknown GRVT position instrument {}", wire.instrument))?;
    if (census && wire.notional.is_none())
        || (wire.size.0 != 0.
            && (wire.entry.is_none()
                || wire.notional.is_none()
                || wire.upnl.is_none()
                || wire.leverage.is_none()
                || wire.liquidation.is_none()))
    {
        return Err("Incomplete GRVT position".into());
    }
    let entry = wire.entry.unwrap_or_default().0;
    let notional = wire.notional.unwrap_or_default().0;
    let upnl = wire.upnl.unwrap_or_default().0;
    let liquidation = wire.liquidation.unwrap_or_default().0;
    let leverage = if wire.leverage.is_some_and(|n| n.0 > 0.) {
        wire.leverage.unwrap_or_default().0
    } else {
        store
            .setting(&market.symbol)
            .map_or(10., |s| s.leverage)
            .max(1.)
    };
    if entry < 0. || liquidation < 0. {
        return Err("Invalid GRVT position amounts".into());
    }
    let margin = margin_type(wire.margin.as_deref())?
        .or_else(|| store.setting(&market.symbol).and_then(|s| s.margin_type));
    Ok(PositionRecord {
        time: nanos(&wire.update_time, now),
        position: Position {
            id: market.symbol.clone(),
            symbol: market.symbol.clone(),
            side: if wire.size.0 < 0. {
                PositionSide::Short
            } else {
                PositionSide::Long
            },
            entry_price: entry,
            notional: notional.abs(),
            leverage,
            margin_type: margin.or(Some(MarginType::Isolated)),
            position_mode: Some(PositionMode::Oneway),
            unrealized_pnl: upnl,
            realized_pnl: wire.realized.map(|n| n.0),
            contracts: wire.size.0.abs(),
            liquidation_price: liquidation,
            margin_size: None,
            last_update: Some(timestamp(&wire.update_time, now)),
        },
    })
}
#[derive(Default, Deserialize)]
struct PrivateMessage<'a> {
    #[serde(borrow, rename = "type", default)]
    kind: Str<'a>,
    #[serde(borrow, rename = "s", alias = "stream", default)]
    stream: Str<'a>,
    #[serde(borrow, rename = "s1", alias = "selector", default)]
    selector: Str<'a>,
    #[serde(borrow, rename = "sn", alias = "sequence_number", default)]
    sequence: Text<'a>,
    #[serde(borrow, rename = "f", alias = "feed", default)]
    feed: Option<&'a RawValue>,
    #[serde(borrow, rename = "e", alias = "error", default)]
    error: Option<crate::wire::Error<'a>>,
    #[serde(borrow, rename = "c", alias = "code", default)]
    code: Text<'a>,
    #[serde(borrow, rename = "r", alias = "result", default)]
    result: Option<crate::wire::SubscriptionResult<'a>>,
    #[serde(borrow, rename = "subs", default)]
    subs: Vec<Str<'a>>,
    #[serde(borrow, rename = "first_sequence_number", default)]
    first: Vec<Text<'a>>,
}
#[derive(Deserialize)]
struct FillWire<'a> {
    #[serde(borrow, rename = "i", alias = "instrument")]
    instrument: Str<'a>,
    #[serde(borrow, rename = "ti", alias = "trade_id")]
    trade_id: Text<'a>,
    #[serde(borrow, rename = "co", alias = "client_order_id", default)]
    client_id: Text<'a>,
    #[serde(borrow, rename = "oi", alias = "order_id", default)]
    native_id: Text<'a>,
    #[serde(rename = "ib", alias = "is_buyer")]
    buyer: bool,
    #[serde(rename = "s", alias = "size")]
    size: Number,
    #[serde(rename = "p", alias = "price")]
    price: Number,
}
/// What an order or fill row reports of an execution, before any gate (TEAL-183).
pub(crate) enum Sighting {
    Execution(crate::trading::cascade::Evidence),
    /// A client ID that rules a bracket out beside a native ID that may be an
    /// entry's: it can't be that entry's fill, but can't be ruled out either.
    Contradicting(crate::trading::cascade::Evidence),
    /// It may report one but can't be attributed.
    Unreadable,
    Nothing,
}
/// The row kinds that report an execution. GRVT's lite names collide across
/// them (`s` is an order's signature but a fill's size; `s1` an order's state
/// but a fill's signer), so each kind is read only for its own fields.
#[derive(Clone, Copy)]
pub(crate) enum Row {
    /// `v1.order` frames and REST order rows.
    Order,
    /// `v1.state` frames.
    State,
    Fill,
}
/// An order row read only for its identity and execution, so a payload the
/// full decoder refuses still names the order it may have executed.
#[derive(Deserialize)]
struct SightedOrder<'a> {
    #[serde(borrow, rename = "sa", alias = "sub_account_id", default)]
    account: Text<'a>,
    #[serde(borrow, rename = "oi", alias = "order_id", default)]
    native: Text<'a>,
    #[serde(borrow, rename = "m", alias = "metadata", default)]
    metadata: Option<RowClient<'a>>,
    #[serde(borrow, rename = "s1", alias = "state", default)]
    state: Option<Traded<'a>>,
}
#[derive(Deserialize)]
struct SightedState<'a> {
    #[serde(borrow, rename = "oi", alias = "order_id", default)]
    native: Text<'a>,
    #[serde(borrow, rename = "co", alias = "client_order_id", default)]
    client: Text<'a>,
    #[serde(borrow, rename = "os", alias = "order_state", default)]
    state: Option<Traded<'a>>,
}
#[derive(Deserialize)]
struct SightedFill<'a> {
    #[serde(borrow, rename = "sa", alias = "sub_account_id", default)]
    account: Text<'a>,
    #[serde(borrow, rename = "oi", alias = "order_id", default)]
    native: Text<'a>,
    #[serde(borrow, rename = "co", alias = "client_order_id", default)]
    client: Text<'a>,
    #[serde(rename = "s", alias = "size", default)]
    size: Option<Number>,
    #[serde(borrow, rename = "et", alias = "event_time", default)]
    time: Text<'a>,
}
#[derive(Deserialize)]
struct Traded<'a> {
    #[serde(rename = "ts", alias = "traded_size")]
    traded: Vec<Number>,
    #[serde(borrow, rename = "ut", alias = "update_time", default)]
    time: Text<'a>,
}
impl Traded<'_> {
    /// Unknown unless every traded size is a valid quantity: a malformed one
    /// is no proof of zero.
    fn executed(&self) -> Option<bool> {
        if self.traded.is_empty() {
            return None;
        }
        self.traded
            .iter()
            .map(|traded| executed(traded.0))
            .try_fold(false, |any, one| Some(any || one?))
    }
}
/// Whether a reported quantity is an execution; `None` for one that is no
/// valid quantity (negative or not finite).
fn executed(quantity: f64) -> Option<bool> {
    (quantity.is_finite() && quantity >= 0.).then_some(quantity > 0.)
}
/// A row's account, native and client IDs, whether it reports an execution,
/// and its GRVT time (0 when unreadable).
type Report<'a> = (Text<'a>, Text<'a>, Text<'a>, Option<bool>, u64);
fn report(row: &str, kind: Row) -> Option<Report<'_>> {
    let time = |state: &Option<Traded<'_>>| {
        state
            .as_ref()
            .and_then(|state| state.time.parse().ok())
            .unwrap_or(0)
    };
    match kind {
        Row::Order => serde_json::from_str::<SightedOrder<'_>>(row).ok().map(|r| {
            let client = r.metadata.map(|m| m.client_id).unwrap_or_default();
            let executed = r.state.as_ref().and_then(Traded::executed);
            (r.account, r.native, client, executed, time(&r.state))
        }),
        Row::State => serde_json::from_str::<SightedState<'_>>(row).ok().map(|r| {
            let executed = r.state.as_ref().and_then(Traded::executed);
            (
                Text::default(),
                r.native,
                r.client,
                executed,
                time(&r.state),
            )
        }),
        Row::Fill => serde_json::from_str::<SightedFill<'_>>(row).ok().map(|r| {
            (
                r.account,
                r.native,
                r.client,
                r.size.and_then(|size| executed(size.0)),
                r.time.parse().unwrap_or(0),
            )
        }),
    }
}
/// Whether an entry-cancel cascade may still act on an ID: a stored order's, a
/// lost copy's, a staged one's (a census row in flight, or an identity being
/// recorded), either side of an identity
/// the native map keeps, or a possible entry's associated native ID while its
/// client ID is held. The store and census track open orders, and lost copies (64) and
/// identities (1,000) are capped; `names_held` adds an entry's legs.
fn holder<'a>(
    native_ids: &'a HashMap<String, String>,
    associations: &'a HashMap<String, String>,
    staged: &'a HashSet<String>,
    store: &'a Store,
) -> impl Fn(&str) -> bool + 'a {
    let stored: HashSet<&str> = store.orders().iter().map(|o| o.id.as_str()).collect();
    let natives: HashSet<&str> = native_ids.values().map(String::as_str).collect();
    let mapped = move |id: &str| {
        stored.contains(id)
            || staged.contains(id)
            || native_ids.contains_key(id)
            || natives.contains(id)
            || store.lost_order(id).is_some()
    };
    let associated: HashMap<&str, Vec<&str>> =
        associations
            .iter()
            .fold(HashMap::new(), |mut by_native, (client, native)| {
                by_native
                    .entry(native.as_str())
                    .or_default()
                    .push(client.as_str());
                by_native
            });
    move |id| {
        mapped(id)
            || associated.get(id).is_some_and(|clients| {
                clients
                    .iter()
                    .any(|client| crate::trading::cascade::names_held(client, &mapped))
            })
    }
}
/// The subaccount a private selector names (`<account>` or `<account>-<feed>`).
fn selector_account(selector: &str) -> Option<&str> {
    let head = selector.split('-').next()?;
    (!head.is_empty() && head.bytes().all(|b| b.is_ascii_digit())).then_some(head)
}
impl Grvt {
    pub(crate) fn command_failed(
        cx: &mut Cx<'_, Pending>,
        command: safe_cex_engine::CommandId,
        error: impl Into<VenueError>,
    ) {
        cx.fail(command, error);
    }
    pub(crate) fn account_headers(&self) -> Vec<(&'static str, String)> {
        let mut headers = vec![("Content-Type", "application/json".into())];
        if let Some(session) = &self.account.session {
            headers.push(("X-Ts-Grvt-Session", session.cookie.clone()));
            headers.push(("Cookie", format!("rm=true; gravity={}", session.cookie)));
            headers.push(("X-Grvt-Account-Id", session.account_id.clone()));
        }
        headers
    }
    pub(crate) fn private_start(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.options.public_data_only {
            return;
        }
        self.account.trading_account_id = self.options.trading_account_id.clone();
        if !self.account.login_pending {
            self.login(cx);
        }
    }
    fn login(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.login_pending
            || self.account.authentication_failed
            || self.account.login_retry.is_some()
        {
            return;
        }
        let Some(key) = self.options.key.as_deref() else {
            cx.notice(
                Level::Error,
                code::CONFIG_INVALID,
                "GRVT private account requires an API key",
            );
            return;
        };
        #[derive(Serialize)]
        struct Body<'a> {
            api_key: &'a str,
        }
        let body = serde_json::to_string(&Body { api_key: key }).expect("serialize login");
        self.account.login_pending = true;
        self.send_login(cx, body, 0);
    }
    /// One session operation per physical login; reissues are new operations.
    fn send_login(&mut self, cx: &mut Cx<'_, Pending>, body: String, attempts: u8) {
        use safe_cex_engine::credential_selection::{CredentialRole, SlotPolicy, Slots};
        use safe_cex_engine::request_context::{Operation, Policy, RetryPolicy, SessionPolicy};
        const HEADERS: &[(&str, &str)] = &[
            ("Content-Type", "application/json"),
            ("X-Grvt-Remember-Me", "true"),
            ("Cookie", "rm=true"),
        ];
        let credential = self.signing.as_ref().and_then(|identity| {
            let slots = Slots::new(Some(identity), None, SlotPolicy::default());
            slots
                .select(CredentialRole::SessionAuth)
                .ok()
                .map(|(selection, id)| selection.authority(id))
        });
        let session = match self.account.login_session.take() {
            Some(session) if cx.session_live(&session) => Ok(session),
            _ => {
                // The body carries the API key: keep it on the primary egress.
                let slots = Slots::new(self.options.key.as_ref(), None, SlotPolicy::default());
                let private_egress = slots
                    .select(CredentialRole::SessionAuth)
                    .ok()
                    .and_then(|(selection, _)| selection.session_egress());
                cx.open_session(SessionPolicy {
                    credential: credential.clone(),
                    repeat_safe: false,
                    private_egress: if credential.is_none() {
                        private_egress
                    } else {
                        None
                    },
                })
            }
        };
        let queued = session.and_then(|session| {
            let context = cx.session_context(
                &session,
                Policy {
                    operation: Operation::Mutation,
                    credential: credential.clone(),
                    // The host default the unmanaged login relied on.
                    timeout_ms: 20_000,
                    pacing: None,
                    retry: RetryPolicy::Never,
                },
            );
            self.account.login_session = Some(session);
            context
        });
        let pending = Pending {
            path: AUTH,
            body: body.clone(),
            job: Job::Account(Request::Login),
            attempts,
            auth_resent: false,
            auth_generation: self.account.generation,
            context: None,
        };
        let refused = match queued {
            Ok(context) => {
                let pending = Pending {
                    context: Some(context.clone()),
                    ..pending
                };
                if let Some(identity) = &self.signing {
                    let recipe = crate::provider::Login::new(
                        identity.credential.clone(),
                        self.options.testnet,
                    );
                    cx.request_signed_managed(
                        context,
                        None,
                        safe_cex_engine::Method::Post,
                        recipe.url(),
                        None,
                        Box::new(recipe),
                        pending,
                    )
                    .err()
                    .map(|(pending, _)| pending)
                } else {
                    cx.request_managed_with_headers(
                        context,
                        None,
                        safe_cex_engine::Method::Post,
                        format!("{}{AUTH}", self.edge()),
                        HEADERS,
                        Some(body),
                        pending,
                    )
                    .err()
                    .map(|(pending, _)| pending)
                }
            }
            Err(_) => Some(pending),
        };
        if refused.is_some() {
            self.retire_login_session(cx);
            self.account_login_unavailable(cx, None);
        }
    }
    pub(crate) fn retire_login_session(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some(session) = self.account.login_session.take() {
            let _ = cx.retire_session(&session);
        }
    }
    /// A login that never produced a response: retire its session and reissue
    /// on a new generation, up to the legacy budget of five.
    pub(crate) fn login_failed(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending) {
        self.retire_login_session(cx);
        if pending.attempts < 5 && !self.account.authentication_failed {
            self.send_login(cx, pending.body, pending.attempts + 1);
        } else {
            self.account_login_unavailable(cx, None);
        }
    }
    /// Record the answered login before its continuation runs.
    pub(crate) fn login_answered(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        context: safe_cex_engine::request_context::Context,
        response: &Response<'_>,
    ) {
        let (cookie, account_id) = session_headers(response);
        if crate::wire::check(response).is_ok() && cookie.is_some() && account_id.is_some() {
            let _ = cx.http_write_fact(
                &context,
                safe_cex_engine::classify::WriteFact::Accepted { order_ids: vec![] },
                None,
            );
            let _ = cx.finish_http_context(&context);
        } else {
            // Unproven: the next login must be a new generation.
            self.retire_login_session(cx);
        }
    }
    pub(crate) fn account_refresh(&mut self, cx: &mut Cx<'_, Pending>, mut pending: Pending) {
        if self.account.authentication_failed {
            self.fail_pending(cx, pending, "GRVT authentication failed closed");
            return;
        }
        pending.auth_resent = true;
        if let Job::Account(request) = &mut pending.job {
            request.reset();
        }
        if pending.auth_generation != self.account.generation && self.account.session.is_some() {
            self.send_request(cx, pending);
            return;
        }
        self.account.waiting.push(pending);
        self.cancel_pong_ping(cx);
        self.account.session = None;
        self.account.unauthenticate();
        if let Some(socket) = self.account.socket.take() {
            cx.close(socket);
        }
        self.account.supervisor.cancel(cx);
        self.login(cx);
    }
    pub(crate) fn take_waiting_trade(
        &mut self,
        command: safe_cex_engine::CommandId,
    ) -> Option<Pending> {
        let index = self.account.waiting.iter().position(|pending| matches!(&pending.job, Job::Trade(request) if request.native_root().is_some_and(|root| matches!(root.owner(), safe_cex_engine::request_context::Owner::Command { id, .. } if id == command))))?;
        Some(self.account.waiting.remove(index))
    }
    pub(crate) fn account_defer(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending) {
        if self.account.authentication_failed {
            self.fail_pending(cx, pending, "GRVT authentication failed closed");
            return;
        }
        self.account.waiting.push(pending);
        self.login(cx);
    }
    pub(crate) fn account_login_unavailable(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        refusal: Option<VenueError>,
    ) {
        self.account.login_pending = false;
        if self.account.login_retry.is_none() {
            self.account.login_retry = Some(cx.set_timer(5_000.));
        }
        cx.notice(
            Level::Warn,
            code::STREAM_UNAVAILABLE,
            "GRVT login is temporarily unavailable; retrying shortly",
        );
        if let Some(error) = refusal {
            for pending in std::mem::take(&mut self.account.waiting) {
                self.on_sign_error(cx, pending, error.clone());
            }
        } else {
            self.fail_waiting(cx);
        }
    }
    fn connect_private(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.authentication_failed
            || self.account.socket.is_some()
            || self.account.supervisor.is_waiting()
            || self.account.trading_account_id.is_none()
        {
            return;
        }
        let Some(session) = self.account.session.as_ref() else {
            return;
        };
        let url = if self.options.testnet {
            "wss://trades.testnet.grvt.io/ws"
        } else {
            "wss://trades.grvt.io/ws"
        };
        let socket = if self.options.session_proxy {
            cx.connect(safe_cex_engine::SocketSpec::new(url).channel(SocketChannel::Private))
        } else {
            cx.connect(
                safe_cex_engine::SocketSpec::new(url)
                    .headers(vec![
                        ("Cookie", format!("rm=true; gravity={}", session.cookie)),
                        ("X-Grvt-Account-Id", session.account_id.clone()),
                    ])
                    .channel(SocketChannel::Private),
            )
        };
        self.account.socket = Some(socket);
        self.account.last_received = cx.now;
        self.account.unauthenticate();
        self.account.supervisor.connecting(cx);
    }
    pub(crate) fn account_open(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId) -> bool {
        if self.account.socket != Some(socket) {
            return false;
        }
        self.cancel_pong_ping(cx);
        self.account.last_received = cx.now;
        self.account.supervisor.opened(cx);
        self.account.healthy_since = None;
        self.account.sequences.clear();
        self.account.first_sequence.clear();
        if self.options.session_proxy {
            #[derive(Serialize)]
            struct Auth<'a> {
                r#type: &'static str,
                session_cookie: String,
                account_id: &'a str,
                testnet: bool,
            }
            if let Some(session) = &self.account.session {
                cx.send(
                    socket,
                    ControlFrame::authentication(
                        serde_json::to_string(&Auth {
                            r#type: "auth",
                            session_cookie: format!("rm=true; gravity={}", session.cookie),
                            account_id: &session.account_id,
                            testnet: self.options.testnet,
                        })
                        .expect("serialize auth"),
                    ),
                );
            }
        } else {
            self.subscribe_private(cx);
        }
        true
    }
    fn subscribe_private(&mut self, cx: &mut Cx<'_, Pending>) {
        let (Some(socket), Some(subaccount)) = (
            self.account.socket,
            self.account.trading_account_id.as_deref(),
        ) else {
            return;
        };
        #[derive(Serialize)]
        struct Subscribe<'a> {
            request_id: u32,
            method: &'static str,
            stream: &'static str,
            feed: [&'a str; 1],
            is_full: bool,
        }
        self.account.authenticated = true;
        self.account.supervisor.authenticated(cx);
        for stream in ["v1.order", "v1.position", "v1.fill"] {
            self.account.request_id += 1;
            cx.send(
                socket,
                ControlFrame::subscription(
                    serde_json::to_string(&Subscribe {
                        request_id: self.account.request_id,
                        method: "subscribe",
                        stream,
                        feed: [subaccount],
                        is_full: false,
                    })
                    .expect("serialize subscription"),
                ),
            );
        }
        // A startup read still running may predate the stream: read again when it settles.
        self.account.orders_again = self.account.orders_pending;
        self.account.positions_again = self.account.positions_pending;
        self.refresh_orders(cx);
        self.refresh_positions(cx);
    }
    fn cancel_pong_ping(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some((timer, _, _)) = self.account.pong_ping.take() {
            cx.clear_timer(timer);
        }
    }
    /// `code` is `auth.rejected` only when GRVT refused the credentials.
    fn fail_authentication(&mut self, cx: &mut Cx<'_, Pending>, code: &'static str) {
        self.fail_authentication_with(cx, code, "GRVT private WebSocket authentication failed closed. Check the API key and account authorization, then reconnect.");
    }
    fn fail_authentication_with(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        code: &'static str,
        message: &str,
    ) {
        self.cancel_pong_ping(cx);
        self.account.authentication_failed = true;
        self.account.unauthenticate();
        self.account.session = None;
        if let Some(socket) = self.account.socket.take() {
            cx.close(socket);
        }
        self.account.supervisor.cancel(cx);
        if let Some(timer) = self.account.login_retry.take() {
            cx.clear_timer(timer);
        }
        self.retire_login_session(cx);
        // Nothing reads the account once login is refused, so the start ends here.
        let refused = code == code::AUTH_REJECTED
            && cx.startup_read_refused(
                &safe_cex_engine::VenueError::new(message)
                    .kind(safe_cex_engine::ErrorKind::AuthInvalid),
            );
        if !refused {
            cx.notice(Level::Error, code, message);
        }
    }
    fn refresh_stream_session(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.login_pending || self.account.authentication_failed {
            return;
        }
        if self
            .account
            .healthy_since
            .is_some_and(|at| cx.now - at >= 300_000.)
        {
            self.account.refresh_attempts = 0;
            self.account.healthy_since = None;
        }
        if self.account.refresh_attempts >= 1 {
            self.fail_authentication(cx, code::STREAM_UNAVAILABLE);
            return;
        }
        self.account.refresh_attempts += 1;
        self.cancel_pong_ping(cx);
        self.account.unauthenticate();
        self.account.session = None;
        if let Some(socket) = self.account.socket.take() {
            cx.close(socket);
        }
        self.account.supervisor.cancel(cx);
        self.login(cx);
    }
    pub(crate) fn account_close(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId) -> bool {
        if self.account.socket != Some(socket) {
            return false;
        }
        self.cancel_pong_ping(cx);
        self.account.socket = None;
        self.account.unauthenticate();
        self.account.orders_revision += 1;
        self.account.positions_revision += 1;
        self.account.sequences.clear();
        self.account.first_sequence.clear();
        if !self.account.authentication_failed {
            self.account.supervisor.retry(cx);
        }
        true
    }
    fn summary(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.summary_pending || self.account.session.is_none() {
            return;
        }
        self.account.summary_pending = true;
        self.request(cx, SUMMARY, "{}".into(), Job::Account(Request::Summary));
    }
    /// The first balance is not left to the slow poll: until it is read, nothing sized from it
    /// can be judged (TEAL-1133).
    fn schedule_summary(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.tick.is_none() {
            self.account.tick = Some(if cx.store.loaded().balance {
                cx.set_poll_timer(60_000.)
            } else {
                cx.set_timer(FIRST_SUMMARY_RETRY_MS)
            });
        }
    }
    pub(crate) fn refresh_orders(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.orders_pending || self.account.session.is_none() {
            return;
        }
        let Some(subaccount) = self.account.trading_account_id.as_deref() else {
            return;
        };
        self.account.orders_pending = true;
        self.account.census_covers = self.account.authenticated.then_some(self.account.misses);
        let body = serde_json::to_string(&SubaccountRequest { sa: subaccount })
            .expect("serialize account");
        self.request(
            cx,
            ORDERS,
            body,
            Job::Account(Request::Orders {
                revision: self.account.orders_revision,
                issued_at: cx.now,
                rows: vec![],
                orders: SnapshotBuilder::default(),
            }),
        );
    }
    /// Nothing polls positions, so whatever takes the list's proof away asks for it again.
    fn relist_positions_in(&mut self, cx: &mut Cx<'_, Pending>, delay_ms: f64) {
        if self.account.positions_timer.is_none() {
            self.account.positions_timer = Some(cx.set_timer(delay_ms));
        }
    }

    pub(crate) fn refresh_positions(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.positions_pending || self.account.session.is_none() {
            return;
        }
        let Some(subaccount) = self.account.trading_account_id.as_deref() else {
            return;
        };
        self.account.positions_pending = true;
        self.account.positions_read += 1;
        let body = serde_json::to_string(&SubaccountRequest { sa: subaccount })
            .expect("serialize account");
        self.request(
            cx,
            POSITIONS,
            body,
            Job::Account(Request::Positions {
                revision: self.account.positions_revision,
                issued_at: cx.now,
                rows: vec![],
                positions: SnapshotBuilder::default(),
            }),
        );
    }
    /// `readPositions`: wait on the next positions read. One already out may predate the
    /// close, so it is followed by a new read and never answers.
    pub(crate) fn read_positions(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.session.is_none()
            || self.account.trading_account_id.is_none()
            || !cx.store.loaded().positions
        {
            let error = VenueError::new("GRVT account is not loaded")
                .kind(safe_cex_engine::ErrorKind::InvalidInput);
            fresh_positions::refuse(cx, error);
            return;
        }
        let need = self.account.positions_read + 1;
        if self.account.fresh_positions.admit(cx, vec![(0, need)]) {
            self.read_owed_positions(cx);
        }
    }
    fn read_owed_positions(&mut self, cx: &mut Cx<'_, Pending>) {
        self.refresh_positions(cx);
        if !self.account.positions_pending && self.account.fresh_positions.owed(0) {
            let error = VenueError::new("GRVT positions could not be read: no session");
            self.account.fresh_positions.failed(cx, 0, u32::MAX, &error);
        }
    }
    /// Read `read` ended and answers who waited on it: `Some` names the unlisted instruments
    /// of a committed list, `None` is a list a newer update overtook, which the timer repeats.
    fn positions_ended(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: u32,
        result: Result<Option<Vec<String>>, VenueError>,
    ) {
        match result {
            Ok(Some(unlisted)) => self
                .account
                .fresh_positions
                .committed(cx, 0, read, &unlisted),
            Ok(None) => {}
            Err(error) => {
                // A refused rate must not be answered by another request at once.
                let limited = error.kind == Some(safe_cex_engine::ErrorKind::RateLimited);
                let through = if limited { u32::MAX } else { read };
                self.account.fresh_positions.failed(cx, 0, through, &error);
            }
        }
        if self.account.fresh_positions.predates(0, read) {
            self.read_owed_positions(cx);
        }
    }
    pub(crate) fn refresh_leverage(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.leverage_pending {
            return;
        }
        let Some(subaccount) = self.account.trading_account_id.as_deref() else {
            return;
        };
        self.account.leverage_pending = true;
        let body = serde_json::to_string(&SubaccountRequest { sa: subaccount })
            .expect("serialize account");
        self.request(
            cx,
            LEVERAGE,
            body,
            Job::Account(Request::Leverage {
                revision: self.account.settings_revision,
                command: None,
                rows: vec![],
                failed: false,
            }),
        );
    }
    pub(crate) fn fetch_leverage_command(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: u32,
        symbol: String,
    ) {
        if cx.store.market(&symbol).is_none() {
            cx.refuse_command(Operation::Read, "Unknown GRVT leverage market");
            return;
        }
        let Some(account) = self.account.trading_account_id.as_deref() else {
            cx.refuse_command(Operation::Read, "GRVT private account is not authenticated");
            return;
        };
        let body =
            serde_json::to_string(&SubaccountRequest { sa: account }).expect("serialize account");
        self.request(
            cx,
            LEVERAGE,
            body,
            Job::Account(Request::Leverage {
                revision: self.account.settings_revision,
                command: Some((command, symbol)),
                rows: vec![],
                failed: false,
            }),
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
                rows, positions, ..
            } => {
                cx.store.invalidate_positions();
                match position(item, cx.store, cx.now, true) {
                    Ok(p) => rows.push(PositionRead::Kept(p)),
                    Err(_) => {
                        let listed =
                            serde_json::from_str::<RowInstrument<'_>>(item)
                                .ok()
                                .map(|row| match market(cx.store, &row.instrument) {
                                    Some(m) => (m.symbol.clone(), true),
                                    None => (row.instrument.to_string(), false),
                                });
                        let symbol = listed.as_ref().map(|(symbol, _)| symbol.clone());
                        let message = match &symbol {
                            Some(symbol) => format!("Skipped malformed GRVT position row {symbol}"),
                            None => {
                                "Skipped malformed GRVT position row without an instrument".into()
                            }
                        };
                        let key = format!("position:{}", symbol.as_deref().unwrap_or_default());
                        // An unlisted instrument hides no position the store could show.
                        let stored = match &listed {
                            Some((symbol, true)) => cx.store.position(symbol).is_some(),
                            Some((_, false)) => true,
                            None => !cx.store.positions().is_empty(),
                        };
                        let level = skip_level(stored);
                        log_skip(cx, &mut self.account.skip_logged, key, level, message);
                        rows.push(match listed {
                            Some((instrument, false)) => PositionRead::Unlisted(instrument),
                            _ => PositionRead::Unreadable,
                        });
                        positions.reject(symbol);
                    }
                }
            }
            Request::Orders { rows, orders, .. } => match decode_order(item, cx.store, cx.now) {
                Ok(o) => {
                    self.account.staged.insert(o.order.id.clone());
                    self.account.staged.extend(o.native_id.clone());
                    // GRVT reported this pair whatever becomes of the census.
                    if let Some(native) = &o.native_id {
                        let since = Since::Created(o.created_ns);
                        self.account.associate(cx.store, &o.order.id, native, since);
                    }
                    if o.order.filled > 0. {
                        let sighting = self.sight(item, Row::Order, || true, None, true);
                        self.account.sighted(cx.store, sighting);
                    }
                    rows.push(o)
                }
                Err(_) => {
                    let sighting = self.sight(item, Row::Order, || false, None, true);
                    self.account.sighted(cx.store, sighting);
                    let label = order_label(item);
                    match self.stored_order_id(cx.store, item) {
                        Ok(Some(id)) => orders.reject(Some(id)),
                        // A foreign row's own id matches no stored order.
                        Ok(None) => orders.reject(Some(label.clone())),
                        Err(()) => orders.reject(None),
                    }
                    let message = if label.is_empty() {
                        "Skipped malformed GRVT order row without an id".into()
                    } else {
                        format!("Skipped malformed GRVT order row {label}")
                    };
                    log_skip(
                        cx,
                        &mut self.account.skip_logged,
                        format!("order:{label}"),
                        Level::Warn,
                        message,
                    );
                }
            },
            Request::Leverage { rows, failed, .. } => {
                match serde_json::from_str::<LeverageWire<'_>>(item) {
                    Ok(w)
                        if w.leverage.0 > 0.
                            && w.min.is_none_or(|n| n.0 > 0.)
                            && w.max.is_none_or(|n| n.0 > 0.) =>
                    {
                        if let Some(m) = market(cx.store, &w.instrument) {
                            let Ok(margin) = margin_type(w.margin.as_deref()) else {
                                *failed = true;
                                return;
                            };
                            rows.push(Leverage {
                                symbol: m.symbol.clone(),
                                value: w.leverage.0,
                                min: w.min.map(|n| n.0),
                                max: w.max.map(|n| n.0),
                                margin,
                            });
                        }
                    }
                    _ => *failed = true,
                }
            }
            Request::Builders { found, failed } => {
                match serde_json::from_str::<BuilderWire<'_>>(item) {
                    Ok(w) => {
                        let expected = if self.options.testnet {
                            BUILDER_TESTNET
                        } else {
                            BUILDER_MAINNET
                        };
                        if found.is_none() && w.address.eq_ignore_ascii_case(expected) {
                            // As in TS, a matching row without a readable cap is authorized;
                            // GRVT itself rejects an order whose builder fee exceeds the cap.
                            *found = Some(match w.cap.map(|n| (n * 10_000.).round()) {
                                Some(raw) if raw < 300. => {
                                    BuilderState::CapTooLow(raw.max(0.) as u32)
                                }
                                _ => BuilderState::Authorized,
                            });
                        }
                    }
                    Err(_) => *failed = true,
                }
            }
            _ => {}
        }
    }
    fn stored_order_id(&self, store: &Store, item: &str) -> Result<Option<String>, ()> {
        let row = serde_json::from_str::<RowIdentity<'_>>(item).map_err(|_| ())?;
        let client = row.metadata.map(|m| m.client_id).unwrap_or_default();
        let native = &*row.id;
        if client.is_empty() && native.is_empty() {
            return Err(());
        }
        if !client.is_empty() && store.order(&client).is_some() {
            return Ok(Some(client.to_string()));
        }
        let matched = (!native.is_empty())
            .then(|| {
                store.orders().iter().find(|o| {
                    o.id == native
                        || self.account.native_ids.get(&o.id).map(String::as_str) == Some(native)
                })
            })
            .flatten();
        if let Some(order) = matched {
            return Ok(Some(order.id.clone()));
        }
        // Unmatched is a foreign order only if every client-keyed order's native id is known.
        let unmapped = store
            .orders()
            .iter()
            .any(|o| o.client_order_id.is_some() && !self.account.native_ids.contains_key(&o.id));
        if unmapped { Err(()) } else { Ok(None) }
    }
    fn remember_identity(&mut self, store: &Store, decoded: &DecodedOrder) {
        let previous = self.account.progress.get(&decoded.order.id);
        let same_lifecycle = previous.is_some_and(|old| {
            old.native_id == decoded.native_id
                && (old.created_ns == 0
                    || decoded.created_ns == 0
                    || old.created_ns == decoded.created_ns)
        });
        let prior_filled = previous
            .filter(|_| same_lifecycle)
            .map_or(0., |old| old.filled);
        let prior_closed = previous
            .filter(|_| same_lifecycle)
            .is_some_and(|old| old.status == OrderStatus::Closed);
        if decoded.order.filled > prior_filled
            || (decoded.order.status == OrderStatus::Closed && !prior_closed)
        {
            self.account.execution_revision += 1;
        }
        self.account.progress.insert(
            decoded.order.id.clone(),
            OrderProgress {
                native_id: decoded.native_id.clone(),
                created_ns: decoded.created_ns,
                updated_ns: decoded.updated_ns,
                filled: decoded.order.filled,
                amount: decoded.order.amount,
                status: decoded.order.status,
            },
        );
        self.account.pending_placements.remove(&decoded.order.id);
        self.account.prior_lifecycle.remove(&decoded.order.id);
        if !self.account.order_times.contains_key(&decoded.order.id) {
            self.account
                .identity_queue
                .push_back(decoded.order.id.clone());
        }
        self.account
            .order_times
            .insert(decoded.order.id.clone(), decoded.updated_ns);
        if decoded.created_ns > 0 {
            self.account
                .order_created
                .insert(decoded.order.id.clone(), decoded.created_ns);
        }
        if let Some(native) = &decoded.native_id {
            self.account.map_native(
                store,
                &decoded.order.id,
                native,
                Since::Created(decoded.created_ns),
            );
        }
        self.account.trim_identities();
    }
    fn accept_order(&mut self, store: &Store, decoded: &DecodedOrder) -> bool {
        let id = &decoded.order.id;
        if self.account.pending_placements.contains_key(id)
            && self
                .account
                .prior_lifecycle
                .get(id)
                .is_some_and(|(created, native)| {
                    (native.is_some() && native == &decoded.native_id)
                        || (decoded.created_ns > 0 && decoded.created_ns <= *created)
                })
        {
            return false;
        }
        let created = self.account.order_created.get(id).copied().unwrap_or(0);
        if decoded.created_ns > 0 && decoded.created_ns < created {
            return false;
        }
        let mut new_lifecycle = created > 0 && decoded.created_ns > created;
        if let Some((time, native)) = self.account.terminal.get(id) {
            if new_lifecycle
                || (decoded.native_id.is_some()
                    && &decoded.native_id != native
                    && decoded.updated_ns > *time
                    && decoded.created_ns >= created)
            {
                new_lifecycle = true;
            } else if !self
                .account
                .acked_cancels
                .get(id)
                .is_some_and(|(native, created_ns)| {
                    (native.is_some() && *native == decoded.native_id)
                        || created_ns.is_some_and(|ns| ns > 0 && ns == decoded.created_ns)
                })
            {
                return false;
            }
        }
        if new_lifecycle {
            self.account.terminal.remove(id);
            self.account.terminal_queue.retain(|old| old != id);
            self.account.acked_cancels.remove(id);
            self.account.order_times.remove(id);
            self.account.unmap_native(id);
            self.account.identity_queue.retain(|old| old != id);
        } else {
            if self
                .account
                .order_times
                .get(id)
                .is_some_and(|old| *old > decoded.updated_ns)
            {
                return false;
            }
            if let (Some(known), Some(incoming)) =
                (self.account.native_ids.get(id), decoded.native_id.as_ref())
                && known != incoming
            {
                return false;
            }
            if store
                .order(id)
                .is_some_and(|old| old.filled > decoded.order.filled)
            {
                return false;
            }
        }
        true
    }
    fn preserve_local_order_fields(&self, store: &Store, decoded: &mut DecodedOrder) {
        if let Some(previous) = store.order(&decoded.order.id)
            && (self
                .account
                .pending_placements
                .contains_key(&decoded.order.id)
                || self
                    .account
                    .order_created
                    .get(&decoded.order.id)
                    .is_some_and(|created| *created == decoded.created_ns)
                || decoded.native_id.as_ref().is_some_and(|native| {
                    self.account.native_ids.get(&decoded.order.id) == Some(native)
                }))
            && decoded.order.parent_id.is_none()
        {
            decoded.order.parent_id = previous.parent_id.clone();
        }
    }
    fn remember_terminal(&mut self, id: String, time: u64, native: Option<String>) {
        if !self.account.terminal.contains_key(&id) {
            self.account.terminal_queue.push_back(id.clone());
        }
        self.account.terminal.insert(id, (time, native));
        while self.account.terminal_queue.len() > RECENT_LIMIT {
            if let Some(id) = self.account.terminal_queue.pop_front() {
                self.account.terminal.remove(&id);
                self.account.acked_cancels.remove(&id);
            }
        }
    }
    pub(crate) fn account_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        if let Err(error) = crate::wire::check(&response) {
            self.account_failed(cx, request, &error);
            return;
        }
        match request {
            Request::Login => {
                self.account.login_pending = false;
                let (cookie, account_id) = session_headers(&response);
                let (Some(cookie), Some(account_id)) = (cookie, account_id) else {
                    self.fail_authentication(cx, code::STREAM_UNAVAILABLE);
                    self.fail_waiting(cx);
                    return;
                };
                self.cancel_pong_ping(cx);
                self.account.session = Some(Session { cookie, account_id });
                self.account.generation += 1;
                if self.account.trading_account_id.is_none()
                    && let Ok(login) = serde_json::from_str::<LoginBody<'_>>(response.body)
                    && valid_account(&login.sub_account_id)
                {
                    self.account.trading_account_id = Some(login.sub_account_id.to_string());
                }
                for pending in std::mem::take(&mut self.account.waiting) {
                    self.send_request(cx, pending);
                }
                if self.account.started {
                    self.connect_private(cx);
                    // A poll that came due without a session asked nothing and left no timer.
                    if self.account.tick.is_none() {
                        self.summary(cx);
                    }
                } else {
                    self.summary(cx);
                }
            }
            Request::Summary => {
                self.account.summary_pending = false;
                match serde_json::from_str::<SummaryEnvelope<'_>>(response.body) {
                    Ok(summary) => {
                        let summary = summary.result;
                        if self.account.trading_account_id.is_none() {
                            self.account.trading_account_id = summary
                                .subaccounts
                                .iter()
                                .find(|a| valid_account(&a.id))
                                .map(|a| a.id.to_string());
                        }
                        let free = summary.available.map_or(summary.equity.0, |n| n.0);
                        let upnl = summary.upnl.map_or_else(
                            || cx.store.positions().iter().map(|p| p.unrealized_pnl).sum(),
                            |n| n.0,
                        );
                        cx.store.set_balance(Balance {
                            total: summary.equity.0,
                            free,
                            used: summary.equity.0 - free,
                            upnl,
                        });
                        if let Some(currencies) =
                            summary.currencies(cx, &mut self.account.skip_logged)
                        {
                            cx.store.set_currency_balances(currencies);
                        }
                    }
                    Err(_) => {
                        cx.notice(
                            Level::Error,
                            code::SNAPSHOT_DISCARDED,
                            "Malformed GRVT account summary; retaining previous balance",
                        );
                    }
                }
                self.start_private_account(cx);
                if cx.store.loaded().positions {
                    self.sync_balance_upnl(cx);
                }
                self.schedule_summary(cx);
            }
            Request::Positions {
                revision,
                issued_at,
                rows: read_rows,
                mut positions,
            } => {
                // One read is out at a time; a refresh below numbers the next.
                let read = self.account.positions_read;
                let (mut rows, mut unlisted, mut unreadable) = (vec![], vec![], false);
                for row in read_rows {
                    match row {
                        PositionRead::Kept(record) => rows.push(record),
                        PositionRead::Unlisted(instrument) => unlisted.push(instrument),
                        PositionRead::Unreadable => unreadable = true,
                    }
                }
                let fresh = if unreadable {
                    Err(VenueError::new("GRVT positions: a row could not be read"))
                } else {
                    Ok((revision == self.account.positions_revision).then_some(unlisted))
                };
                self.account.positions_pending = false;
                if std::mem::take(&mut self.account.positions_again) {
                    self.refresh_positions(cx);
                }
                if revision == self.account.positions_revision {
                    let mut seen: HashSet<_> = rows.iter().map(|p| p.position.id.clone()).collect();
                    rearm_skips(
                        &mut self.account.skip_logged,
                        "position:",
                        positions.rejected() == 0,
                        rows.iter()
                            .map(|p| p.position.symbol.as_str())
                            .filter(|symbol| positions.allows_absence(&symbol.to_string())),
                    );
                    for record in rows {
                        let time = record.time;
                        let position = record.position;
                        if self
                            .account
                            .position_times
                            .get(&position.id)
                            .is_some_and(|old| *old > time)
                        {
                            if let Some(previous) = cx.store.position(&position.id) {
                                positions.push(previous.clone());
                            }
                        } else {
                            self.account
                                .position_times
                                .insert(position.id.clone(), time);
                            if cx.store.position(&position.id).map_or_else(
                                || {
                                    cx.store.setting(&position.symbol).is_some_and(|s| {
                                        s.margin_type != position.margin_type
                                            || s.leverage != position.leverage
                                    })
                                },
                                |old| {
                                    old.margin_type != position.margin_type
                                        || old.leverage != position.leverage
                                },
                            ) {
                                self.account.settings_revision += 1;
                            }
                            if let Some(margin) = position.margin_type {
                                cx.store.update_setting(&position.symbol, |s| {
                                    s.margin_type = Some(margin)
                                });
                            }
                            if position.contracts != 0.0 || position.notional != 0.0 {
                                positions.push(position);
                            }
                        }
                    }
                    let complete = positions.rejected() == 0;
                    let accepted =
                        positions.commit(cx.store.positions().iter().cloned(), |p| p.id.clone());
                    seen.extend(accepted.iter().map(|p| p.id.clone()));
                    for previous in cx.store.positions() {
                        if !seen.contains(&previous.id) {
                            let time = self
                                .account
                                .position_times
                                .entry(previous.id.clone())
                                .or_default();
                            *time = (*time).max(nanos("", issued_at));
                        }
                    }
                    cx.store.set_positions(accepted);
                    cx.store.reconcile_positions(complete);
                    if cx.store.loaded().positions_stale {
                        self.relist_positions_in(cx, RELIST_MS);
                    }
                    self.sync_balance_upnl(cx);
                } else {
                    cx.store.set_positions(cx.store.positions().to_vec());
                    // A relist's longer wait must not hold up whoever asked.
                    if let Some(relist) = self.account.positions_timer.take() {
                        cx.clear_timer(relist);
                    }
                    self.account.positions_timer = Some(cx.set_timer(500.));
                }
                self.positions_ended(cx, read, fresh);
            }
            Request::Orders {
                revision,
                issued_at,
                rows,
                orders: mut snapshot,
            } => {
                self.account.orders_pending = false;
                // Taken before any re-issue replaces it.
                let covers = self.account.census_covers.take();
                if std::mem::take(&mut self.account.orders_again) {
                    self.refresh_orders(cx);
                }
                // A census read on a live stream after the last miss has read what it missed.
                if self.account.authenticated && covers == Some(self.account.misses) {
                    self.account.missed = None;
                }
                if revision == self.account.orders_revision {
                    rearm_skips(
                        &mut self.account.skip_logged,
                        "order:",
                        snapshot.rejected() == 0,
                        rows.iter()
                            .map(|d| d.order.id.as_str())
                            .filter(|id| snapshot.allows_absence(&id.to_string())),
                    );
                    for mut decoded in rows {
                        self.preserve_local_order_fields(cx.store, &mut decoded);
                        if !self.accept_order(cx.store, &decoded) {
                            if let Some(previous) = cx.store.order(&decoded.order.id) {
                                snapshot.push(previous.clone());
                            }
                        } else if decoded.order.status == OrderStatus::Open {
                            self.remember_identity(cx.store, &decoded);
                            snapshot.push(decoded.order);
                        }
                    }
                    let orders =
                        snapshot.commit(cx.store.orders().iter().cloned(), |o| o.id.clone());
                    for previous in cx.store.orders() {
                        if !orders.iter().any(|order| order.id == previous.id) {
                            self.remember_terminal(
                                previous.id.clone(),
                                nanos("", issued_at),
                                self.account.native_ids.get(&previous.id).cloned(),
                            );
                        }
                    }
                    cx.store.set_orders(orders);
                } else {
                    cx.store.set_orders_part(cx.store.orders().to_vec(), None);
                    if self.account.orders_timer.is_none() {
                        self.account.orders_timer = Some(cx.set_timer(1_000.));
                    }
                }
                self.account.staged.clear();
            }
            Request::Leverage {
                revision,
                command,
                rows,
                failed,
            } => {
                if command.is_none() {
                    self.account.leverage_pending = false;
                }
                let answer = command
                    .as_ref()
                    .and_then(|(_, symbol)| rows.iter().find(|row| &row.symbol == symbol))
                    .map(|row| row.value);
                if !failed && revision == self.account.settings_revision {
                    for row in rows {
                        cx.store.update_setting(&row.symbol, |s| {
                            s.leverage = row.value;
                            if let Some(margin) = row.margin {
                                s.margin_type = Some(margin);
                            }
                        });
                        cx.store.update_positions(|p| {
                            if p.symbol == row.symbol {
                                p.leverage = row.value;
                                if row.margin.is_some() {
                                    p.margin_type = row.margin;
                                }
                            }
                        });
                        cx.store.update_markets(|m| {
                            if m.symbol == row.symbol {
                                if let Some(min) = row.min {
                                    m.limits.leverage.min = min;
                                }
                                if let Some(max) = row.max {
                                    m.limits.leverage.max = max;
                                }
                            }
                        });
                    }
                } else {
                    let message = "Malformed GRVT leverage settings; retaining previous settings";
                    if let Some((command, _)) = &command {
                        cx.command_error(*command, message);
                    } else {
                        cx.notice(Level::Error, code::SNAPSHOT_DISCARDED, message);
                    }
                }
                if let Some((command, _)) = command {
                    #[derive(Serialize)]
                    #[serde(rename_all = "camelCase")]
                    struct Fetched {
                        buy_leverage: f64,
                        sell_leverage: f64,
                    }
                    let result: Result<String, String> = if failed {
                        Err("GRVT’s leverage reply couldn’t be read".into())
                    } else if revision != self.account.settings_revision {
                        Err("GRVT leverage settings changed during read; retry query".into())
                    } else {
                        answer
                            .ok_or_else(|| {
                                "GRVT response omitted requested instrument leverage".into()
                            })
                            .map(|value| {
                                serde_json::to_string(&Fetched {
                                    buy_leverage: value,
                                    sell_leverage: value,
                                })
                                .expect("serialize leverage")
                            })
                    };
                    match result {
                        Ok(data) => cx.done(command, data),
                        Err(error) => Self::command_failed(cx, command, error),
                    };
                }
                if !failed && revision != self.account.settings_revision {
                    self.refresh_leverage(cx);
                }
            }
            Request::Builders { found, failed } => match (found, failed) {
                (None, true) => {
                    self.builder_failed(cx, "malformed GRVT builder authorization list");
                }
                (found, _) => {
                    self.account.builder = found.unwrap_or(BuilderState::Unauthorized);
                    self.account.builder_error = None;
                    self.builder_checked(cx);
                }
            },
        }
    }
    pub(crate) fn account_response_headers(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        generation: u64,
        response: &Response<'_>,
    ) {
        if generation != self.account.generation {
            return;
        }
        let (cookie, account_id) = session_headers(response);
        if let Some(session) = &mut self.account.session {
            let mut changed = false;
            if let Some(cookie) = cookie
                && cookie != session.cookie
            {
                session.cookie = cookie;
                changed = true;
            }
            if let Some(account_id) = account_id
                && account_id != session.account_id
            {
                session.account_id = account_id;
                changed = true;
            }
            if changed {
                self.cancel_pong_ping(cx);
                self.account.generation += 1;
                self.account.unauthenticate();
                if let Some(socket) = self.account.socket.take() {
                    cx.close(socket);
                }
                self.account.supervisor.cancel(cx);
                if self.account.started {
                    self.connect_private(cx);
                }
            }
        }
    }
    pub(crate) fn check_builder(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.builder == BuilderState::Checking || self.options.skip_builder_fee {
            return;
        }
        self.account.builder = BuilderState::Checking;
        self.account.builder_attempt = 0;
        self.send_builder_check(cx);
    }
    // TS budget: three tries with 2s/4s backoff, so queued writes are not held for long.
    pub(crate) fn builder_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        error: impl Into<VenueError>,
    ) {
        let error = error.into();
        let budget_refused = error.kind == Some(safe_cex_engine::ErrorKind::RateLimited)
            && error.outcome == Some(safe_cex_engine::Outcome::NotSent);
        if !budget_refused
            && self.account.builder_attempt < 2
            && !self.account.authentication_failed
        {
            self.account.builder_attempt += 1;
            let delay = 2_000. * f64::from(self.account.builder_attempt);
            self.account.builder_retry = Some(cx.set_timer(delay));
            return;
        }
        cx.notice(
            Level::Warn,
            code::REQUEST_FAILED,
            format!(
                "GRVT builder authorization check failed; rechecking before next order: {}",
                error.message
            ),
        );
        self.account.builder = BuilderState::Unknown;
        self.account.builder_error = Some(error);
        self.builder_checked(cx);
    }
    fn send_builder_check(&mut self, cx: &mut Cx<'_, Pending>) {
        self.request(
            cx,
            BUILDERS,
            "{}".into(),
            Job::Account(Request::Builders {
                found: None,
                failed: false,
            }),
        );
    }
    fn fail_waiting(&mut self, cx: &mut Cx<'_, Pending>) {
        for pending in std::mem::take(&mut self.account.waiting) {
            self.fail_pending(cx, pending, "GRVT session refresh failed");
        }
    }
    fn start_private_account(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.started {
            return;
        }
        cx.store.set_hedged(false);
        let symbols: Vec<_> = cx
            .store
            .markets()
            .iter()
            .map(|m| m.symbol.clone())
            .collect();
        for symbol in symbols {
            cx.store.update_setting(&symbol, |s| {
                if !s.leverage.is_finite() {
                    s.leverage = 10.;
                }
                s.margin_type = Some(MarginType::Isolated);
            });
        }
        if self.account.trading_account_id.is_some() {
            self.account.started = true;
            self.refresh_leverage(cx);
            self.check_builder(cx);
            self.connect_private(cx);
            self.refresh_positions(cx);
            self.refresh_orders(cx);
        } else {
            cx.notice(
                Level::Error,
                code::CONFIG_INVALID,
                "GRVT trading account ID was not returned; configure a subaccount",
            );
            cx.store.set_orders_part(cx.store.orders().to_vec(), None);
            cx.store.set_positions(cx.store.positions().to_vec());
        }
    }
    pub(crate) fn account_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        error: impl Into<VenueError>,
    ) {
        let error = error.into();
        match request {
            Request::Login => {
                self.account.login_pending = false;
                let refused =
                    error.message.contains("(HTTP 401") || error.message.contains("(HTTP 403");
                if refused && error.message.contains(", code 1008)") {
                    self.fail_authentication_with(cx, code::AUTH_REJECTED, IP_NOT_WHITELISTED);
                } else {
                    self.fail_authentication(
                        cx,
                        if refused {
                            code::AUTH_REJECTED
                        } else {
                            code::STREAM_UNAVAILABLE
                        },
                    );
                }
                self.fail_waiting(cx);
            }
            Request::Summary => {
                self.account.summary_pending = false;
                self.start_private_account(cx);
                self.schedule_summary(cx);
            }
            Request::Positions { .. } => {
                let read = self.account.positions_read;
                self.account.positions_pending = false;
                if std::mem::take(&mut self.account.positions_again) {
                    self.refresh_positions(cx);
                }
                cx.store.set_positions(cx.store.positions().to_vec());
                self.relist_positions_in(cx, RELIST_MS);
                self.positions_ended(cx, read, Err(error));
            }
            Request::Orders { .. } => {
                self.account.orders_pending = false;
                self.account.census_covers = None;
                self.account.staged.clear();
                if std::mem::take(&mut self.account.orders_again) {
                    self.refresh_orders(cx);
                }
                cx.store.set_orders_part(cx.store.orders().to_vec(), None);
                // Nothing else lists orders after a stream gap.
                if cx.store.loaded().orders_stale && self.account.orders_timer.is_none() {
                    self.account.orders_timer = Some(cx.set_timer(RELIST_MS));
                }
            }
            Request::Leverage { command, .. } => {
                if let Some((command, _)) = command {
                    cx.command_error(
                        command,
                        "GRVT private request failed; retaining previous account state",
                    );
                    let error = if error.kind == Some(safe_cex_engine::ErrorKind::RateLimited)
                        && error.outcome == Some(safe_cex_engine::Outcome::NotSent)
                    {
                        error
                    } else {
                        VenueError::new("GRVT leverage request failed")
                    };
                    Self::command_failed(cx, command, error);
                    return;
                } else {
                    self.account.leverage_pending = false;
                }
            }
            Request::Builders { .. } => {
                self.builder_failed(cx, error);
                return;
            }
        }
        cx.retried_failure(
            "grvt.account:1815",
            "GRVT private request failed; retaining previous account state",
        );
    }
    pub(crate) fn account_message(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        socket: SocketId,
        text: &str,
    ) -> bool {
        if self.account.socket != Some(socket) {
            return false;
        }
        self.account.last_received = cx.now;
        self.account.supervisor.received(cx.now);
        self.account.ping_sent = false;
        if text == "pong" {
            self.cancel_pong_ping(cx);
            if self.account.authenticated && !self.account.authentication_failed {
                self.account.pong_ping =
                    Some((cx.set_timer(5_000.), socket, self.account.generation));
            }
            return true;
        }
        if text == "ping" {
            cx.send(socket, ControlFrame::heartbeat("pong"));
            return true;
        }
        #[derive(Deserialize)]
        struct PositionTopic<'a> {
            #[serde(borrow, rename = "s", alias = "stream")]
            stream: Str<'a>,
            #[serde(borrow, default, rename = "r", alias = "result")]
            result: Option<&'a RawValue>,
            #[serde(borrow, default, rename = "first_sequence_number")]
            first: Option<&'a RawValue>,
        }
        if self.account.authenticated
            && serde_json::from_str::<PositionTopic<'_>>(text).is_ok_and(|event| {
                // Only an acknowledgement PrivateMessage would accept skips the fence.
                let acknowledgement = event.first.is_some_and(|raw| {
                    serde_json::from_str::<Vec<Text<'_>>>(raw.get())
                        .is_ok_and(|seq| !seq.is_empty())
                });
                event.stream == "v1.position" && event.result.is_none() && !acknowledgement
            })
        {
            cx.store.invalidate_positions();
            self.account.positions_revision += 1;
            self.relist_positions_in(cx, 500.);
        }
        let Ok(message) = serde_json::from_str::<PrivateMessage<'_>>(text) else {
            self.account.miss(crate::trading::cascade::BLIND);
            cx.notice(
                Level::Warn,
                code::STREAM_MALFORMED,
                "Malformed GRVT private message",
            );
            return true;
        };
        let code = message.error.as_ref().map_or(&*message.code, |e| &*e.code);
        if message.kind == "error" || code == "1000" {
            self.refresh_stream_session(cx);
            return true;
        }
        if message.kind == "auth_success" {
            if !self.account.authenticated {
                self.subscribe_private(cx);
            }
            return true;
        }
        if code == "1008" {
            cx.notice(Level::Error, code::AUTH_REJECTED, IP_NOT_WHITELISTED);
            return true;
        }
        if !code.is_empty() && code != "0" {
            cx.notice(
                Level::Error,
                code::STREAM_UNAVAILABLE,
                format!("GRVT private stream rejected (code {code})"),
            );
            return true;
        }
        if let Some(feed) = message.feed {
            self.observe_frame(cx, &message.stream, &message.selector, feed.get());
        }
        if !self.account.authenticated {
            return true;
        }
        if let Some(ack) = message.result {
            self.private_ack(cx, &ack.stream, &ack.subs, &ack.first);
            return true;
        }
        if !message.first.is_empty() {
            self.private_ack(cx, &message.stream, &message.subs, &message.first);
            return true;
        }
        let Some(feed) = message.feed else {
            return true;
        };
        if matches!(
            &*message.stream,
            "v1.order" | "v1.state" | "v1.cancel" | "v1.position" | "v1.fill"
        ) && !message.sequence.is_empty()
        {
            let Ok(sequence) = message.sequence.parse::<u64>() else {
                self.private_gap(cx, socket);
                return true;
            };
            if sequence != 0 {
                let selector = self.private_selector(&message.selector).to_owned();
                let key = (message.stream.to_string(), selector);
                let previous = self.account.sequences.get(&key).copied();
                if previous.is_some_and(|old| sequence <= old) {
                    return true;
                }
                let expected = previous
                    .and_then(|old| old.checked_add(1))
                    .or_else(|| self.account.first_sequence.get(&key).copied())
                    .or_else(|| {
                        self.account
                            .first_sequence
                            .get(&(message.stream.to_string(), String::new()))
                            .copied()
                    });
                if expected.is_some_and(|expected| sequence != expected)
                    || self.account.sequences.len() > cx.store.markets().len() * 6 + 6
                {
                    self.private_gap(cx, socket);
                    return true;
                }
                self.account.sequences.insert(key, sequence);
            }
        }
        match &*message.stream {
            "v1.order" | "v1.state" | "v1.cancel" => {
                match decode_order(feed.get(), cx.store, cx.now) {
                    Ok(mut decoded) => {
                        self.account.healthy_since.get_or_insert(cx.now);
                        self.account.orders_revision += 1;
                        self.preserve_local_order_fields(cx.store, &mut decoded);
                        if !self.accept_order(cx.store, &decoded) {
                            return true;
                        }
                        self.remember_identity(cx.store, &decoded);
                        let updated_ns = decoded.updated_ns;
                        let native = decoded.native_id;
                        let mut order = decoded.order;
                        if matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled) {
                            // A sparse terminal frame keeps the lifecycle's known native id:
                            // a None would let its later frames pass as a new lifecycle.
                            let native = native.or_else(|| {
                                self.account
                                    .acked_cancels
                                    .remove(&order.id)
                                    .and_then(|(native, _)| native)
                                    .or_else(|| {
                                        self.account
                                            .terminal
                                            .get(&order.id)
                                            .and_then(|(_, native)| native.clone())
                                    })
                            });
                            self.account.acked_cancels.remove(&order.id);
                            self.remember_terminal(order.id.clone(), updated_ns, native);
                            cx.store.remove_orders(&[&order.id]);
                        } else if !self.account.terminal.contains_key(&order.id)
                            && cx.store.order(&order.id).is_none_or(|old| {
                                old.last_update <= order.last_update && old.filled <= order.filled
                            })
                        {
                            if self.account.acked_cancels.contains_key(&order.id) {
                                order.status = OrderStatus::Canceling;
                            }
                            cx.store.upsert_order(order);
                        }
                    }
                    Err(_) => cx.notice(
                        Level::Warn,
                        code::STREAM_MALFORMED,
                        "Malformed GRVT order event; reconciling",
                    ),
                }
                if let Some(timer) = self.account.orders_timer.take() {
                    cx.clear_timer(timer);
                }
                self.account.orders_timer = Some(cx.set_timer(1_000.));
            }
            "v1.position" => {
                match position(feed.get(), cx.store, cx.now, false) {
                    Ok(record) => {
                        self.account.healthy_since.get_or_insert(cx.now);
                        let time = record.time;
                        let position = record.position;
                        if self
                            .account
                            .position_times
                            .get(&position.id)
                            .is_none_or(|old| *old <= time)
                        {
                            self.account
                                .position_times
                                .insert(position.id.clone(), time);
                            if cx.store.position(&position.id).map_or_else(
                                || {
                                    cx.store.setting(&position.symbol).is_some_and(|s| {
                                        s.margin_type != position.margin_type
                                            || s.leverage != position.leverage
                                    })
                                },
                                |old| {
                                    old.margin_type != position.margin_type
                                        || old.leverage != position.leverage
                                },
                            ) {
                                self.account.settings_revision += 1;
                            }
                            if let Some(margin) = position.margin_type {
                                cx.store.update_setting(&position.symbol, |s| {
                                    s.margin_type = Some(margin)
                                });
                            }
                            cx.store.upsert_position(position);
                        }
                        self.sync_balance_upnl(cx);
                    }
                    Err(_) => cx.notice(
                        Level::Warn,
                        code::STREAM_MALFORMED,
                        "Malformed GRVT position event; reconciling",
                    ),
                }
                self.relist_positions_in(cx, 500.);
            }
            "v1.fill" => {
                if let Ok(fill) = serde_json::from_str::<FillWire<'_>>(feed.get())
                    && fill.size.0 > 0.
                    && fill.price.0 > 0.
                    && !fill.trade_id.is_empty()
                    && let Some(market) = market(cx.store, &fill.instrument)
                {
                    self.account.healthy_since.get_or_insert(cx.now);
                    let key = format!("{}:{}", market.id, fill.trade_id);
                    if self.account.fills.insert(key.clone()) {
                        self.account.execution_revision += 1;
                        self.account.fill_queue.push_back(key);
                        while self.account.fill_queue.len() > RECENT_LIMIT {
                            if let Some(old) = self.account.fill_queue.pop_front() {
                                self.account.fills.remove(&old);
                            }
                        }
                        let id = if !fill.client_id.is_empty() && &*fill.client_id != "0" {
                            fill.client_id.to_string()
                        } else {
                            self.account
                                .native_ids
                                .iter()
                                .find(|(_, native)| native.as_str() == &*fill.native_id)
                                .map_or_else(|| fill.native_id.to_string(), |(id, _)| id.clone())
                        };
                        // GRVT keys orders by a reusable client id: the claim
                        // keys on the native id (AGT-196). Native only.
                        #[cfg(not(target_arch = "wasm32"))]
                        let (symbol, client) = (market.symbol.clone(), id.clone());
                        cx.fill(Fill {
                            id: Some(fill.trade_id.to_string()),
                            order_id: id,
                            symbol: market.symbol.clone(),
                            side: if fill.buyer {
                                OrderSide::Buy
                            } else {
                                OrderSide::Sell
                            },
                            price: fill.price.0,
                            amount: fill.size.0,
                        });
                        #[cfg(not(target_arch = "wasm32"))]
                        cx.order_native_id(&symbol, &client, &fill.native_id, Some(&fill.trade_id));
                    }
                }
            }
            _ => {}
        }
        true
    }
    pub(crate) fn account_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        if self.account.builder_retry == Some(timer) {
            self.account.builder_retry = None;
            self.send_builder_check(cx);
            return true;
        }
        if self
            .account
            .pong_ping
            .is_some_and(|(pending, _, _)| pending == timer)
        {
            let (_, socket, generation) =
                self.account.pong_ping.take().expect("matched pong timer");
            if self.account.socket == Some(socket)
                && self.account.generation == generation
                && self.account.authenticated
                && !self.account.authentication_failed
            {
                cx.send(socket, ControlFrame::heartbeat("ping"));
            }
        } else if self.account.login_retry == Some(timer) {
            self.account.login_retry = None;
            self.login(cx);
        } else if self.account.supervisor.owns_timer(timer) {
            match self.account.supervisor.on_timer(cx, timer) {
                SocketTick::Reconnect => self.connect_private(cx),
                SocketTick::TimedOut(_) => {
                    if let Some(socket) = self.account.socket {
                        cx.close(socket);
                        self.account_close(cx, socket);
                    }
                }
                SocketTick::Ping
                    if self.account.authenticated
                        && cx.now - self.account.last_received >= 60_000.
                        && !self.account.ping_sent =>
                {
                    if let Some(socket) = self.account.socket {
                        cx.send(socket, ControlFrame::heartbeat("ping"));
                        self.account.ping_sent = true;
                    }
                }
                _ => {}
            }
        } else if self.account.tick == Some(timer) {
            self.account.tick = None;
            self.summary(cx);
        } else if self.account.orders_timer == Some(timer) {
            self.account.orders_timer = None;
            self.refresh_orders(cx);
        } else if self.account.positions_timer == Some(timer) {
            self.account.positions_timer = None;
            self.read_owed_positions(cx);
        } else {
            return false;
        }
        true
    }
    fn private_selector<'a>(&self, selector: &'a str) -> &'a str {
        let Some(account) = self.account.trading_account_id.as_deref() else {
            return selector;
        };
        if selector == account {
            ""
        } else {
            selector
                .strip_prefix(&format!("{account}-"))
                .unwrap_or(selector)
        }
    }
    fn private_ack(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        stream: &str,
        subs: &[Str<'_>],
        first: &[Text<'_>],
    ) {
        for (selector, number) in subs.iter().zip(first) {
            if self.account.first_sequence.len() > cx.store.markets().len() * 6 + 6 {
                break;
            }
            if let Ok(number) = number.parse::<u64>() {
                let key = (
                    stream.to_owned(),
                    self.private_selector(selector).to_owned(),
                );
                self.account.first_sequence.entry(key).or_insert(number);
            }
        }
    }
    /// A private frame's execution is retained before the authentication,
    /// sequence, dedup or lifecycle gates can drop it (TEAL-183).
    fn observe_frame(&mut self, cx: &Cx<'_, Pending>, stream: &str, selector: &str, feed: &str) {
        // A cancel status frame reports no execution.
        let kind = match stream {
            "v1.order" => Row::Order,
            "v1.state" => Row::State,
            "v1.fill" => Row::Fill,
            _ => return,
        };
        let valid = || match kind {
            Row::Fill => serde_json::from_str::<FillWire<'_>>(feed).is_ok_and(|fill| {
                fill.size.0 > 0.
                    && fill.price.0 > 0.
                    && !fill.trade_id.is_empty()
                    && market(cx.store, &fill.instrument).is_some()
            }),
            Row::Order | Row::State => decode_order(feed, cx.store, cx.now).is_ok(),
        };
        let sighting = self.sight(
            feed,
            kind,
            valid,
            Some(selector),
            self.account.authenticated,
        );
        self.account.sighted(cx.store, sighting);
    }
    /// What an order or fill row reports of an execution an entry-cancel cascade
    /// may act on. `valid` is the full decoder's verdict; `scoped` holds when the
    /// source carries only this account's rows (its REST reply, its live stream).
    pub(crate) fn sight(
        &self,
        row: &str,
        kind: Row,
        valid: impl FnOnce() -> bool,
        selector: Option<&str>,
        scoped: bool,
    ) -> Sighting {
        let Some((account, native, client, executed, at)) = report(row, kind) else {
            return Sighting::Unreadable;
        };
        if executed == Some(false) {
            return Sighting::Nothing;
        }
        let client = &*client;
        let client = if client == "0" { "" } else { client };
        let native = if matches!(&*native, "0" | "0x0" | "0x00") {
            ""
        } else {
            &*native
        };
        let contradicting = !crate::trading::cascade::entry_fill(client);
        if contradicting && native.is_empty() {
            return Sighting::Nothing;
        }
        if client.is_empty() && native.is_empty() {
            return Sighting::Unreadable;
        }
        // A row another subaccount names is never this entry's; one this account
        // isn't proven to own may be, so it only raises doubt.
        let named: Vec<&str> = [
            (!account.is_empty()).then_some(&*account),
            selector.and_then(selector_account),
        ]
        .into_iter()
        .flatten()
        .collect();
        let ours = self.account.trading_account_id.as_deref();
        let proven = if named.is_empty() {
            scoped
        } else if ours.is_some_and(|ours| named.iter().all(|account| *account == ours)) {
            true
        } else if ours.is_some_and(|ours| named.iter().all(|account| *account != ours)) {
            return Sighting::Nothing;
        } else {
            false
        };
        // A report that carries no time may be as late as any.
        let at = if at == 0 { u64::MAX } else { at };
        if contradicting {
            return Sighting::Contradicting(crate::trading::cascade::Evidence {
                client: client.to_owned(),
                native: native.to_owned(),
                proven: false,
                at,
            });
        }
        Sighting::Execution(crate::trading::cascade::Evidence {
            client: client.to_owned(),
            native: native.to_owned(),
            proven: proven && executed == Some(true) && valid(),
            at,
        })
    }
    fn private_gap(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId) {
        cx.notice(
            Level::Warn,
            code::WS_DISCONNECTED,
            "GRVT private sequence gap; reconnecting and reconciling account state",
        );
        cx.close(socket);
        self.account_close(cx, socket);
        self.refresh_orders(cx);
        self.refresh_positions(cx);
    }
    pub(crate) fn sync_balance_upnl(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.account.started {
            return;
        }
        let updates: Vec<_> = cx
            .store
            .positions()
            .iter()
            .filter_map(|position| {
                let last = cx.store.ticker(&position.symbol)?.last;
                if last <= 0. || position.entry_price <= 0. {
                    return None;
                }
                let direction = if position.side == PositionSide::Long {
                    1.
                } else {
                    -1.
                };
                let upnl = direction * (last - position.entry_price) * position.contracts;
                upnl.is_finite().then(|| (position.id.clone(), upnl))
            })
            .collect();
        if !updates.is_empty() {
            cx.store.update_positions(|p| {
                if let Some((_, upnl)) = updates.iter().find(|(id, _)| id == &p.id) {
                    p.unrealized_pnl = *upnl;
                }
            });
        }
        // Profit alone is no balance: an unread one stays unread (TEAL-1133).
        if !cx.store.loaded().balance {
            return;
        }
        let mut balance = cx.store.balance().clone();
        balance.upnl = cx.store.positions().iter().map(|p| p.unrealized_pnl).sum();
        cx.store.set_balance(balance);
    }
}
#[derive(Serialize)]
struct SubaccountRequest<'a> {
    sa: &'a str,
}
fn valid_account(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) && text.parse::<u64>().is_ok()
}
fn session_headers(response: &Response<'_>) -> (Option<String>, Option<String>) {
    let cookie = response
        .header("x-ts-grvt-session")
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            response
                .headers
                .lines()
                .filter_map(|line| line.split_once(':'))
                .filter(|(name, _)| name.trim().eq_ignore_ascii_case("set-cookie"))
                .find_map(|(_, value)| {
                    value
                        .trim()
                        .strip_prefix("gravity=")
                        .and_then(|v| v.split(';').next())
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned)
                })
        });
    let account = response
        .header("x-grvt-account-id")
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    (cookie, account)
}

impl Request {
    pub(crate) fn startup_sections(&self) -> safe_cex_engine::startup::Sections {
        use safe_cex_engine::startup::Sections as S;
        match self {
            Self::Summary => S::BALANCE,
            Self::Positions { .. } => S::POSITIONS,
            Self::Orders { .. } => S::ORDERS,
            Self::Login => S::ACCOUNT,
            _ => S::NONE,
        }
    }
}

#[cfg(test)]
#[path = "entry_fills_tests.rs"]
mod entry_fills_tests;
#[cfg(test)]
#[path = "login_preparation_tests.rs"]
mod login_preparation_tests;
