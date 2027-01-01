//! Independent settlement-account reconciliation and authenticated AOP stream.
pub use crate::account_wire::Context;
use crate::account_wire::{AccountRow, OrderRow, PositionRow, integer, order_side};
use crate::read_owners::Background;
use crate::{Pending, PhemexPerpetuals};
use safe_cex_engine::ControlFrame;
use safe_cex_engine::Level;
use safe_cex_engine::backoff::Backoff;
use safe_cex_engine::coverage::{RowReports, SnapshotBuilder};
use safe_cex_engine::credential_selection::PrimaryReason;
use safe_cex_engine::fresh_positions::FreshPositions;
use safe_cex_engine::json::ArrayAt;
use safe_cex_engine::log::code;
use safe_cex_engine::model::*;
use safe_cex_engine::request_context::{Context as ReadContext, Error as ReadError};
use safe_cex_engine::selected_read::{ReadRequest, ReadRole};
use safe_cex_engine::setting_holds::SettingKey;
use safe_cex_engine::socket::Config;
use safe_cex_engine::socket_lifecycle::{
    AuthEvidence, AuthMode, AuthRecovery, Control, ControlPolicy, EncodedBatch, FeedId, FeedPolicy,
    Interest, Invalidation, LifecycleEvent, RetireReason, SocketError, TrafficPolicy,
};
use safe_cex_engine::text::JoinWith;
use safe_cex_engine::{Cx, Fill, Method, Response, SocketId, TimerId};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};

/// How long an unreadable-only hold keeps the stream before one refresh (TEAL-935 B4).
const UNREADABLE_BACKSTOP_MS: f64 = 15. * 60_000.;
const CURRENCIES: [&str; 2] = ["USDT", "USDC"];
/// Missed reads before a currency stops holding back the others: a slow one still does.
const UNREAD_MISSES: u32 = 3;
/// Phemex TE_CANNOT_FIND_WALLET_OF_THIS_CURRENCY.
const NO_WALLET: i64 = 11097;
const RETAINED_EVENTS: usize = 20_000;
const SNAPSHOT_DEADLINE_MS: f64 = 20_000.;
const SOCKET: Config = Config {
    connect_timeout_ms: 15_000.,
    auth_timeout_ms: Some(SNAPSHOT_DEADLINE_MS),
    idle_timeout_ms: 12_500.,
    ping_interval_ms: Some(5_000.),
    backoff_base_ms: 1_000.,
    backoff_cap_ms: 16_000.,
    stable_ms: 30_000.,
};
#[derive(Default)]
struct Slice {
    positions_clean: bool,
    /// While clean, what its list could not show, by `RowAdmission::unproven`.
    positions_missing: Vec<String>,
    /// `None` until a read or an account push carries this currency.
    balance: Option<Balance>,
    /// The venue's last answer: the account has no wallet in this currency.
    no_wallet: bool,
    /// Reads failed or unanswered in a row without ever giving a balance.
    misses: u32,
    revision: u64,
    last_timestamp: u64,
}
pub struct Request {
    cycle: u64,
    currency: usize,
    write_revision: u64,
    slice_revision: u64,
    position_observation: u64,
    positions: SnapshotBuilder<String, Position>,
    contexts: HashMap<String, Context>,
    versions: HashMap<String, u64>,
    /// An owned row sits outside a catalogue still loading; the slice keeps its last snapshot.
    hold: bool,
}
impl Request {
    /// Rejects every position id a row on `symbol` may carry; its legs keep their stored copies.
    /// An owned row with no stored copy is reported as an error: it commits as flat.
    fn reject(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        logged: &mut RowReports<String>,
        symbol: &str,
        size: f64,
        missing: &str,
        message: String,
    ) {
        let stored = cx.store.positions().iter().any(|p| p.symbol == symbol);
        let level = if size != 0. && !stored {
            Level::Error
        } else {
            Level::Warn
        };
        let key = format!("{}:{symbol}", CURRENCIES[self.currency]);
        log_skip(cx, logged, key, level, message);
        for id in [
            symbol.to_owned(),
            format!("{symbol}:long"),
            format!("{symbol}:short"),
        ] {
            self.positions.reject_in(Some(id), missing);
        }
    }
}
/// Logs a skipped row once per `key` until it maps again; polls would otherwise repeat it.
fn log_skip(
    cx: &mut Cx<'_, Pending>,
    logged: &mut RowReports<String>,
    key: String,
    level: Level,
    message: impl Into<String>,
) {
    logged.report(cx, key, level, message);
}
/// A per-symbol open-order read issued after a placement outcome went unknown.
/// Only an HTTP read started after the failure can prove which of its orders exist.
pub struct OrdersRead {
    symbol: String,
    generation: u64,
    snapshot: Option<safe_cex_engine::store::OrderSnapshotToken>,
    /// Amended orders whose listed price this read, sent after their acks, moves.
    amended: Vec<String>,
}
#[derive(Default)]
struct Reconcile {
    generation: u64,
    reading: bool,
    context: Option<ReadContext>,
    not_before: f64,
    failures: u32,
    incomplete: u32,
    abandoned: bool,
    /// clOrdIDs of unknown-outcome placements, tagged with the generation that owes their read.
    lost: Vec<(String, u64)>,
    /// An unknown outcome here names no order, so no order seen can settle it early.
    unnamed: bool,
    /// Partly filled snapshot rows the active list must confirm, or they are gone.
    unconfirmed: Vec<String>,
    /// Long-resting limit rows the periodic read checks; absent from a short list, they are gone.
    resting: Vec<String>,
    /// Lost placements a later cancel-all must still cancel if the read reveals them.
    cancel: Vec<(String, u64)>,
    /// An outrun census already asked its orders again; a second outrun waits for frames.
    amend_reasked: bool,
    /// Amended orders an amend census owes a listed price, tagged with the generation
    /// that owes them: a read only settles what was owed when it went out (TEAL-226).
    amended: Vec<(String, u64)>,
    /// Clean reads since the burst's census that could not prove an amended price.
    amend_unproven: u32,
    /// Opened by an amend census alone: once its amends retire, nothing else is owed.
    amend_only: bool,
}
impl Reconcile {
    /// Every order this symbol's unknown outcomes could have left is already in view, so its
    /// read need not wait for their signatures to expire. A failed read keeps its backoff.
    fn landed(&self, store: &safe_cex_engine::Store) -> bool {
        !(self.unnamed || self.reading || self.abandoned || self.lost.is_empty())
            && (self.failures, self.incomplete) == (0, 0)
            && (self.lost.iter()).all(|(id, _)| {
                (store.orders().iter()).any(|order| order.client_order_id.as_ref() == Some(id))
            })
    }
}
/// The census a symbol's amend burst asks for 250 ms after its last ack, and the
/// confirming one 2 s after it, for a replica that lagged past the first (TEAL-226).
#[derive(Default)]
struct AmendCensus {
    ids: Vec<String>,
    census: Option<TimerId>,
    confirm: Option<TimerId>,
}
/// An accepted amend's price, owed until source evidence shows it on the row or the
/// order ends. Its deadline bounds the wait whatever reads fail or are outrun.
struct AmendAccepted {
    symbol: String,
    price: f64,
    deadline: TimerId,
    /// Frame-fed: no census runs, so only the source's frames settle it.
    frame_fed: bool,
}
const AMEND_CENSUS_MS: f64 = 250.;
const AMEND_CONFIRM_MS: f64 = 2_000.;
/// Clean reads that can't prove an amended price (the 20-row cut, foreign rows, an omission)
/// before the amend is reported unconfirmed instead of read again.
const AMEND_UNPROVEN_READS: u32 = 4;
/// How long an accepted amend may stay unproven, across failed and outrun reads or
/// frame-fed silence, before it is reported unconfirmed and its wait retires.
pub(crate) const AMEND_DEADLINE_MS: f64 = 30_000.;
/// An open-order read with the rows it listed for amended orders.
pub(crate) type AmendRead<'a> = (&'a OrdersRead, &'a HashMap<String, (Order, u64)>);
/// Reads with rows this engine cannot map before giving up on a symbol.
const INCOMPLETE_READS: u32 = 3;
const RESTING_ROWS_READ_MS: f64 = 60_000.;
/// When a replacement waiting on its cancel reads the account again.
const REPLACE_WAIT_REFRESH_MS: [f64; 2] = [3_000., 6_000.];
/// The list's page size is unverified; a list this long may be cut, so absence proves nothing.
const RESTING_LIST_MAX_ROWS: usize = 20;
#[derive(Deserialize)]
struct OrdersEnvelope<'a> {
    code: i64,
    #[serde(default, borrow)]
    data: Option<&'a RawValue>,
}
#[derive(Deserialize)]
struct OrdersPage<'a> {
    #[serde(borrow)]
    rows: Vec<&'a RawValue>,
}
/// A read refused over the key: HTTP or body 401 or 403.
/// A typed cause for a failing account read: a refused key, or a rate limit.
pub(crate) fn read_refusal(response: &Response<'_>) -> Option<safe_cex_engine::VenueError> {
    key_refusal(response).or_else(|| {
        (response.status == 429).then(|| {
            safe_cex_engine::VenueError::new(format!(
                "Phemex HTTP 429: {}",
                safe_cex_engine::diagnostic::venue_reason(response.body)
            ))
            .kind(safe_cex_engine::ErrorKind::RateLimited)
        })
    })
}
/// Phemex's definite answer that the account has no wallet in the currency asked for.
pub(crate) fn no_wallet(response: &Response<'_>) -> bool {
    #[derive(Deserialize)]
    struct Evidence {
        code: i64,
    }
    response.status < 500
        && !matches!(response.status, 401 | 403 | 429)
        && serde_json::from_str::<Evidence>(response.body).is_ok_and(|e| e.code == NO_WALLET)
}
pub(crate) fn key_refusal(response: &Response<'_>) -> Option<safe_cex_engine::VenueError> {
    #[derive(Deserialize)]
    struct Evidence<'a> {
        #[serde(default)]
        code: Option<i64>,
        #[serde(borrow, default)]
        msg: std::borrow::Cow<'a, str>,
    }

    let evidence = serde_json::from_str::<Evidence<'_>>(response.body).ok();
    let code = evidence.as_ref().and_then(|e| e.code);
    if !matches!(response.status, 401 | 403) && !matches!(code, Some(401 | 403)) {
        return None;
    }
    // Phemex answers a key bound to another IP in plain text: 401 Request IP mismatch.
    let detail = safe_cex_engine::diagnostic::venue_reason(
        evidence.as_ref().map_or(response.body, |e| &*e.msg),
    );
    let error = safe_cex_engine::VenueError::new(format!(
        "Phemex refused the API key{}",
        safe_cex_engine::diagnostic::bracketed(&detail)
    ))
    .kind(safe_cex_engine::ErrorKind::AuthInvalid)
    .venue_message(detail);
    Some(if response.body.contains("IP mismatch") {
        error.ip_whitelist_refused()
    } else {
        error
    })
}
/// How soon `readPositions` tries again after a read a newer stream frame overrode.
const FRESH_POSITIONS_RETRY_MS: f64 = 500.0;
const FRESH_PAUSED: &str = "Phemex account reads are paused after a rate limit";
#[derive(Default)]
pub struct State {
    pub(crate) fresh_positions: FreshPositions,
    /// The typed cause of the read failure being delivered, for its waiters.
    pub(crate) read_error: Option<safe_cex_engine::VenueError>,
    started: bool,
    cycle: u64,
    pending: u8,
    reads: [Option<ReadContext>; 2],
    failed: bool,
    failures: u32,
    deadline: Option<TimerId>,
    refresh: Option<TimerId>,
    write_revision: u64,
    order_revision: u64,
    slices: [Slice; 2],
    position_observation: u64,
    contexts: HashMap<String, Context>,
    confirmed_modes: HashMap<String, PositionMode>,
    order_sides: HashMap<String, String>,
    /// Orders whose last row did not say whether they have a stop loss and take profit.
    legs_unread: HashSet<String>,
    feed: Option<FeedId>,
    open: bool,
    authenticated: bool,
    snapshot: bool,
    /// The order revision the coming list must still match; `None` when a write was unfinished
    /// as the list was asked for, so the list may or may not show what it did.
    snapshot_revision: Option<u64>,
    snapshot_retry: Option<TimerId>,
    snapshot_retry_attempt: u8,
    /// The list is stale only because working orders the SDK cannot read still rest: a new
    /// snapshot would list them again, so the stream is not refreshed until they end.
    unreadable_hold: bool,
    /// Under the hold, a rare refresh in case the stream never delivers the order's end.
    unreadable_backstop: Option<TimerId>,
    sequence: Option<u64>,
    next_id: Cell<u64>,
    terminals: HashMap<String, u64>,
    terminal_queue: VecDeque<(String, u64)>,
    terminal_floor: u64,
    order_versions: HashMap<String, u64>,
    order_replacements: HashMap<String, ReplacementEvidence>,
    position_versions: HashMap<String, u64>,
    position_absent: HashSet<String>,
    fills: HashSet<String>,
    fill_queue: VecDeque<(String, u64)>,
    fill_floor: u64,
    uncertain_fills: HashMap<String, (String, u64)>,
    uncertainty_overflow: bool,
    reconcile: HashMap<String, Reconcile>,
    reconcile_timer: Option<TimerId>,
    resting_timer: Option<TimerId>,
    amend_census: HashMap<String, AmendCensus>,
    /// Each accepted amend's price, until source evidence settles it or its deadline.
    amend_accepted: HashMap<String, AmendAccepted>,
    /// Re-reads while a replacement waits on its cancel: a read already in flight
    /// when the cancel landed shows the old order, and nothing else asks again.
    replace_refresh: Vec<TimerId>,
    /// Limit rows open at the last periodic tick: only these are old enough to check.
    resting_seen: HashSet<String>,
    /// `{currency}:{symbol}` (or `{currency}:` for an unreadable row) of skips already logged.
    skip_logged: RowReports<String>,
    /// Frame-fed: the data source's unknown-outcome clOrdIDs and fill uncertainty.
    source_lost: HashSet<String>,
    source_unreconciled_fills: bool,
}
impl State {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn apply_settings(
        &mut self,
        symbol: &str,
        leverage: Option<f64>,
        side: Option<PositionSide>,
        margin: Option<MarginType>,
        mode: Option<PositionMode>,
    ) {
        if let Some(context) = self.contexts.get_mut(symbol) {
            if let Some(leverage) = leverage {
                if side != Some(PositionSide::Short) {
                    context.long_leverage = leverage;
                }
                if side != Some(PositionSide::Long) {
                    context.short_leverage = leverage;
                }
            }
            if let Some(margin) = margin {
                context.margin_type = margin;
            }
            if let Some(mode) = mode {
                context.mode = mode;
            }
        }
        if let Some(mode) = mode {
            // A mode-only ACK does not establish margin or either leverage rail.
            self.confirmed_modes.insert(symbol.to_string(), mode);
        }
    }
    pub fn terminal(&mut self, id: &str, now: f64) {
        self.remember_terminal(id.to_string(), (now * 1e6) as u64);
        self.order_revision += 1;
    }
    pub fn context(&self, symbol: &str) -> Option<Context> {
        self.contexts.get(symbol).copied()
    }
    pub fn any_hedged(&self) -> bool {
        self.contexts
            .values()
            .any(|context| context.mode == PositionMode::Hedged)
            || self
                .confirmed_modes
                .values()
                .any(|mode| *mode == PositionMode::Hedged)
    }
    pub fn mode(&self, symbol: &str) -> Option<PositionMode> {
        self.confirmed_modes
            .get(symbol)
            .copied()
            .or_else(|| self.context(symbol).map(|c| c.mode))
    }
    /// Data source: the write-path state a frame-fed engine needs (VENUE_STATE).
    pub(crate) fn export_venue_state(&self) -> crate::venue_state::VenueState {
        crate::venue_state::VenueState {
            contexts: self.contexts.iter().map(|(s, c)| (s.clone(), *c)).collect(),
            confirmed: self
                .confirmed_modes
                .iter()
                .map(|(s, m)| (s.clone(), *m))
                .collect(),
            sides: self
                .order_sides
                .iter()
                .map(|(i, s)| (i.clone(), s.clone()))
                .collect(),
            legs_unread: self.legs_unread.iter().cloned().collect(),
            lost: self
                .reconcile
                .values()
                .flat_map(|entry| entry.lost.iter().chain(&entry.cancel))
                .map(|(id, _)| id.clone())
                .collect(),
            unreconciled_fills: self.has_unreconciled_fills(),
        }
    }
    /// Frame-fed: the source's state replaces what this engine would have read,
    /// except a setting this engine confirmed that the source has not re-read.
    /// Returns whether a held position mode was kept over the source's.
    pub(crate) fn apply_venue_state(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut state: crate::venue_state::VenueState,
    ) -> bool {
        let symbols: HashSet<String> = self
            .contexts
            .keys()
            .chain(self.confirmed_modes.keys())
            .cloned()
            .collect();
        let mut kept_mode = false;
        for symbol in &symbols {
            kept_mode |= self.keep_held(cx, &mut state, symbol);
        }
        self.replace_venue_state(state);
        kept_mode
    }
    /// A held key the source now reports is released; one it contradicts keeps
    /// this engine's value in `state`.
    fn keep_held(
        &self,
        cx: &mut Cx<'_, Pending>,
        state: &mut crate::venue_state::VenueState,
        symbol: &str,
    ) -> bool {
        let mut kept_mode = false;
        let key = SettingKey::PositionMode(symbol.into());
        if cx.setting_held(&key)
            && let Some(mine) = self.mode(symbol)
        {
            let source = (state.confirmed.get(symbol).copied())
                .or_else(|| state.contexts.get(symbol).map(|c| c.mode));
            if source == Some(mine) {
                cx.release_setting(&key);
            } else {
                state.confirmed.insert(symbol.into(), mine);
                if let Some(context) = state.contexts.get_mut(symbol) {
                    context.mode = mine;
                }
                kept_mode = true;
            }
        }
        let Some(mine) = self.context(symbol) else {
            return kept_mode;
        };
        let margin = SettingKey::MarginType(symbol.into());
        let leverage = SettingKey::Leverage(symbol.into());
        if !cx.setting_held(&margin) && !cx.setting_held(&leverage) {
            return kept_mode;
        }
        // A source with no context for the symbol has not confirmed it either.
        let reported = state.contexts.get(symbol).copied();
        let source = state.contexts.entry(symbol.into()).or_insert(mine);
        if cx.setting_held(&margin) {
            if reported.is_some_and(|r| r.margin_type == mine.margin_type) {
                cx.release_setting(&margin);
            }
            source.margin_type = mine.margin_type;
        }
        if cx.setting_held(&leverage) {
            let same = |a: f64, b: f64| a.to_bits() == b.to_bits();
            if reported.is_some_and(|r| {
                same(r.long_leverage, mine.long_leverage)
                    && same(r.short_leverage, mine.short_leverage)
            }) {
                cx.release_setting(&leverage);
            }
            source.long_leverage = mine.long_leverage;
            source.short_leverage = mine.short_leverage;
        }
        kept_mode
    }
    fn replace_venue_state(&mut self, state: crate::venue_state::VenueState) {
        self.contexts = state.contexts.into_iter().collect();
        self.confirmed_modes = state.confirmed.into_iter().collect();
        self.order_sides = state.sides.into_iter().collect();
        self.legs_unread = state.legs_unread.into_iter().collect();
        self.source_lost = state.lost.into_iter().collect();
        self.source_unreconciled_fills = state.unreconciled_fills;
    }
    /// Frame-fed: the source's order snapshot is this engine's, once it has loaded;
    /// a lost placement the source's orders now show is no longer lost.
    pub(crate) fn frame_ingested(
        &mut self,
        orders: bool,
        orders_loaded: bool,
        client_ids: &HashSet<String>,
    ) {
        // A create-ack sent before these orders must not upsert over them.
        if orders {
            self.order_revision += 1;
        }
        self.authenticated = orders_loaded;
        self.snapshot = orders_loaded;
        self.open = orders_loaded;
        for entry in self.reconcile.values_mut() {
            entry.lost.retain(|(id, _)| !client_ids.contains(id));
            entry.cancel.retain(|(id, _)| !client_ids.contains(id));
        }
        self.reconcile
            .retain(|_, entry| !entry.lost.is_empty() || !entry.cancel.is_empty());
    }
    /// Frame-fed: removes each symbol's lost placements whose signed expiry
    /// is at or before its `cover`, returning the symbol and that expiry.
    pub(crate) fn take_proven_lost(
        &mut self,
        cover: impl Fn(&str) -> Option<f64>,
    ) -> Vec<(String, f64)> {
        let proven: Vec<_> = (self.reconcile.iter())
            .filter(|(symbol, entry)| cover(symbol).is_some_and(|cover| entry.not_before <= cover))
            .map(|(symbol, entry)| (symbol.clone(), entry.not_before))
            .collect();
        for (symbol, _) in &proven {
            self.reconcile.remove(symbol);
        }
        proven
    }
    pub fn orders_ready(&self) -> bool {
        self.authenticated && self.snapshot && self.open && !self.uncertainty_overflow
    }
    pub fn order_revision(&self) -> u64 {
        self.order_revision
    }
    /// Whether `id` is the clOrdID of a placement whose outcome is still unknown.
    pub fn lost_client(&self, id: &str) -> bool {
        self.source_lost.contains(id)
            || self.reconcile.values().any(|entry| {
                entry
                    .lost
                    .iter()
                    .chain(&entry.cancel)
                    .any(|(lost, _)| lost == id)
            })
    }
    pub fn has_unreconciled_fills(&self) -> bool {
        self.uncertainty_overflow
            || !self.uncertain_fills.is_empty()
            || self.source_unreconciled_fills
    }
    pub fn has_unreconciled_fills_for(&self, symbol: &str, id: &str) -> bool {
        self.uncertainty_overflow
            || self.source_unreconciled_fills
            || self
                .uncertain_fills
                .iter()
                .any(|(order, (filled_symbol, _))| {
                    order == id || filled_symbol.eq_ignore_ascii_case(symbol)
                })
    }
    /// `seen`: what the store holds stays true though this row leaves them out, as in the answer to
    /// a write of ours. Returns whether the order is not known since this row.
    fn note_legs(&mut self, row: &OrderRow<'_>, seen: bool) -> bool {
        if row.names_legs() {
            self.legs_unread.remove(row.order_id.as_ref());
            return false;
        }
        !seen && !row.terminal() && self.legs_unread.insert(row.order_id.to_string())
    }
    pub(crate) fn legs_unread(&self, id: &str) -> bool {
        self.legs_unread.contains(id)
    }
    pub fn order_pos_side(&self, id: &str) -> Option<&str> {
        self.order_sides
            .get(id.split("__").next().unwrap_or(id))
            .map(String::as_str)
    }
    pub fn pos_side(&self, symbol: &str, side: OrderSide, reduce: bool) -> Option<&'static str> {
        Some(match (self.mode(symbol)?, side, reduce) {
            (PositionMode::Oneway, _, _) => "Merged",
            (PositionMode::Hedged, OrderSide::Buy, false)
            | (PositionMode::Hedged, OrderSide::Sell, true) => "Long",
            _ => "Short",
        })
    }
    fn remember_terminal(&mut self, id: String, version: u64) {
        if self.terminals.contains_key(&id) {
            return;
        }
        self.order_sides.remove(&id);
        self.legs_unread.remove(&id);
        self.terminals.insert(id.clone(), version);
        self.terminal_queue.push_back((id, version));
        while self.terminal_queue.len() > RETAINED_EVENTS {
            if let Some((id, version)) = self.terminal_queue.pop_front() {
                self.terminals.remove(&id);
                self.order_versions.remove(&id);
                self.terminal_floor = self.terminal_floor.max(version);
            }
        }
    }
}
#[derive(Deserialize)]
struct AccountEnvelope<'a> {
    code: i64,
    #[serde(borrow)]
    data: AccountData<'a>,
}
#[derive(Deserialize)]
struct AccountData<'a> {
    #[serde(borrow)]
    account: AccountRow<'a>,
    #[serde(borrow)]
    positions: &'a RawValue,
}
#[derive(Deserialize)]
struct Message<'a> {
    #[serde(default, deserialize_with = "optional_integer")]
    id: Option<u64>,
    #[serde(default, borrow)]
    result: Option<&'a RawValue>,
    #[serde(default, borrow)]
    method: &'a str,
    #[serde(rename = "type", default, borrow)]
    kind: &'a str,
    #[serde(default, deserialize_with = "integer")]
    timestamp: u64,
    #[serde(default, deserialize_with = "optional_integer")]
    sequence: Option<u64>,
    #[serde(default, borrow)]
    orders_p: Option<&'a RawValue>,
    #[serde(default, borrow)]
    positions_p: Option<&'a RawValue>,
    #[serde(default, borrow)]
    accounts_p: Option<&'a RawValue>,
}
/// Phemex documents no `user.auth` failure. Live, 6012 ("invalid login token") answers a wrong key
/// or secret AND an expired or too-distant expiry (a clock fault), and 6001 a malformed request, so
/// the code is kept as evidence and no auth kind is claimed (TEAL-806). The reply text never leaves.
fn auth_refusal(error: Option<&RawValue>) -> safe_cex_engine::VenueError {
    #[derive(Deserialize)]
    struct ReplyCode {
        code: i64,
    }

    // Text fields do not affect admission of the code.
    let code = error
        .filter(|raw| raw.get().starts_with('{'))
        .and_then(|raw| serde_json::from_str::<ReplyCode>(raw.get()).ok())
        .map(|reply| reply.code)
        .filter(|code| code.unsigned_abs() < 100_000_000);
    let mut refusal =
        safe_cex_engine::VenueError::new("Phemex private websocket authentication rejected");
    refusal.venue_code = code.map(|code| code.to_string());
    refusal
}
fn optional_integer<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    #[derive(Deserialize)]
    struct Number(#[serde(deserialize_with = "integer")] u64);
    Ok(Option::<Number>::deserialize(d)?.map(|n| n.0))
}
/// A row that leaves out the stop loss or take profit says nothing of it: the one the store holds
/// stays, leg and all.
fn with_held_legs(
    store: &safe_cex_engine::Store,
    row: &OrderRow<'_>,
    mut orders: Vec<Order>,
) -> Vec<Order> {
    let held = (store.order(&row.order_id)).filter(|order| order.status == OrderStatus::Open);
    let (Some(held), false) = (held, row.terminal() || row.names_legs()) else {
        return orders;
    };
    for (named, suffix) in [
        (row.stop_loss_rp, "__stop_loss"),
        (row.take_profit_rp, "__take_profit"),
    ] {
        if named.is_some() {
            continue;
        }
        if suffix == "__stop_loss" {
            orders[0].stop_loss = held.stop_loss;
        } else {
            orders[0].take_profit = held.take_profit;
        }
        let leg = store.order(&format!("{}{suffix}", row.order_id));
        orders.extend(leg.filter(|leg| leg.status == OrderStatus::Open).cloned());
    }
    orders
}

impl PhemexPerpetuals {
    pub(crate) fn start_account(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.started || cx.frame_fed() {
            return;
        }
        self.account.started = true;
        if self.options.public_data_only || self.credentials.is_none() {
            cx.store.set_balance(Balance::default());
            cx.store.set_positions(vec![]);
            cx.store.set_orders(vec![]);
            return;
        }
        cx.store.set_hedged(true);
        self.account_cycle(cx);
        self.account_connect(cx);
        if !cx.frame_fed() && self.account.resting_timer.is_none() {
            self.account.resting_timer = Some(cx.set_timer(RESTING_ROWS_READ_MS));
        }
    }
    pub(crate) fn account_write(&mut self, _cx: &mut Cx<'_, Pending>) {
        self.account.write_revision += 1;
        self.account.order_revision += 1;
    }
    /// Refresh now and again at 3 s and 6 s, inside a replacement's cancel wait.
    pub(crate) fn replace_wait_refresh(&mut self, cx: &mut Cx<'_, Pending>) {
        self.account_refresh(cx);
        for delay in REPLACE_WAIT_REFRESH_MS {
            self.account.replace_refresh.push(cx.set_timer(delay));
        }
    }
    pub(crate) fn account_refresh(&mut self, cx: &mut Cx<'_, Pending>) {
        // Frame-fed: the data source's frames carry every account change; nothing is read here.
        if cx.frame_fed() {
            return;
        }
        if !self.account.started {
            self.start_account(cx);
            return;
        }
        if self.credentials.is_none() || self.options.public_data_only || self.account.pending != 0
        {
            return;
        }
        if let Some(timer) = self.account.refresh.take() {
            cx.clear_timer(timer);
        }
        self.account_cycle(cx);
    }
    fn account_cycle(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.pending != 0 || cx.frame_fed() {
            return;
        }
        if cx.now < self.paused_until {
            self.account.refresh = Some(cx.set_timer(self.paused_until - cx.now));
            return;
        }
        self.account.cycle += 1;
        self.account.pending = 3;
        self.account.failed = false;
        self.account.deadline = Some(cx.set_timer(20_000.));
        for (currency, name) in CURRENCIES.iter().enumerate() {
            let request = Request {
                cycle: self.account.cycle,
                currency,
                write_revision: self.account.write_revision,
                slice_revision: self.account.slices[currency].revision,
                position_observation: self.account.position_observation,
                positions: SnapshotBuilder::default(),
                contexts: HashMap::new(),
                versions: HashMap::new(),
                hold: false,
            };
            let read = match self.background_read(cx, ReadRole::Read { scope: None }) {
                Ok(read) => read,
                Err(error) => {
                    self.account_failed(cx, request, &error.message);
                    continue;
                }
            };
            self.account.reads[currency] = Some(read.context().clone());
            let path = "/g-accounts/accountPositions";
            let query = format!("currency={name}");
            let queued = read.queue(
                cx,
                ReadRequest {
                    method: Method::Get,
                    url: format!("{}{path}?{query}", self.rest()),
                    body: None,
                    stream: Some(ArrayAt::Path(&["data", "positions"])),
                },
                |identity| {
                    Box::new(crate::dispatch_signing::Http::new(
                        identity.clone(),
                        self.options.testnet,
                        Method::Get,
                        path.into(),
                        query,
                        None,
                    ))
                },
                |read| {
                    Pending::Account(Background {
                        read,
                        native: request,
                    })
                },
            );
            if let Err((Pending::Account(read), error)) = queued {
                self.account_read_failed(cx, read, &error.read_venue_error().message);
            }
        }
    }
    fn account_connect(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Err(error) = self.connect_account_socket(cx) {
            if let Some(feed) = self.account.feed {
                cx.stop_socket_feed(feed);
            }
            cx.notice(
                Level::Error,
                code::SUBSCRIPTION_REJECTED,
                format!("Phemex private socket admission failed: {error:?}"),
            );
        }
    }
    fn connect_account_socket(&mut self, cx: &mut Cx<'_, Pending>) -> Result<(), SocketError> {
        let feed = match self.account.feed {
            Some(feed) => {
                if cx.socket_epoch(feed).is_some() {
                    return Ok(());
                }
                feed
            }
            None => {
                let feed = cx.register_socket_feed_with_snapshot(FeedPolicy {
                    role: safe_cex_engine::SocketChannel::Private,
                    supervision: SOCKET,
                    auth: AuthMode::Required,
                    recovery: AuthRecovery::Reconnect,
                    permanent_refusal_group: None,
                    traffic: TrafficPolicy::PongOnly,
                    controls: ControlPolicy::Native,
                    invalidation: Invalidation::Required,
                    subscription_interval_ms: 0.,
                    close_floors: &[],
                    data_silence: None,
                })?;
                self.account.feed = Some(feed);
                feed
            }
        };
        cx.connect_socket(feed, self.ws())?;
        self.account.authenticated = false;
        self.account.open = false;
        self.account.snapshot = false;
        self.account.sequence = None;
        Ok(())
    }
    fn account_finish(&mut self, cx: &mut Cx<'_, Pending>, currency: usize, failed: bool) {
        self.account.pending &= !(1 << currency);
        self.account.failed |= failed;
        if self.account.pending != 0 {
            return;
        }
        if let Some(timer) = self.account.deadline.take() {
            cx.clear_timer(timer);
        }
        self.account.failures = if self.account.failed {
            self.account.failures.saturating_add(1)
        } else {
            0
        };
        let wait = if self.account.failed {
            cx.jittered(Backoff::new(1_000.0, 4, f64::INFINITY).delay(self.account.failures))
        } else {
            2_000.
        };
        self.account.refresh = Some(cx.set_poll_timer_with_bounds(
            2_000.,
            safe_cex_engine::PollTimerBounds {
                not_before_ms: self.paused_until.max(if self.account.failed {
                    cx.now + wait
                } else {
                    f64::NEG_INFINITY
                }),
                ..Default::default()
            },
        ));
        self.read_fresh_positions_again(cx);
    }
    /// `readPositions`: wait on each currency's next read. One already out may
    /// predate the close, so it is followed by a new read and never answers.
    pub(crate) fn read_positions(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.account.started || self.credentials.is_none() || self.options.public_data_only {
            let error = safe_cex_engine::VenueError::new("Phemex account is not loaded")
                .kind(safe_cex_engine::ErrorKind::InvalidInput);
            safe_cex_engine::fresh_positions::refuse(cx, error);
            return;
        }
        if cx.now < self.paused_until {
            let wait = self.paused_until - cx.now;
            let error = safe_cex_engine::fresh_positions::rate_limited(FRESH_PAUSED, wait);
            safe_cex_engine::fresh_positions::refuse(cx, error);
            return;
        }
        let need = self.account.cycle as u32 + 1;
        let legs = (0..CURRENCIES.len() as u8).map(|key| (key, need)).collect();
        if self.account.fresh_positions.admit(cx, legs) {
            self.retry_fresh_positions(cx);
        }
    }
    /// At once for a waiter the last cycle predates, else once a stream frame
    /// that held the read can have passed.
    fn read_fresh_positions_again(&mut self, cx: &mut Cx<'_, Pending>) {
        let read = self.account.cycle as u32;
        let keys = 0..CURRENCIES.len() as u8;
        let fresh = &self.account.fresh_positions;
        if keys.clone().any(|key| fresh.predates(key, read)) {
            self.retry_fresh_positions(cx);
        } else if keys.into_iter().any(|key| fresh.owed(key)) {
            if let Some(timer) = self.account.refresh.take() {
                cx.clear_timer(timer);
            }
            self.account.refresh = Some(cx.set_timer(FRESH_POSITIONS_RETRY_MS));
        }
    }
    fn retry_fresh_positions(&mut self, cx: &mut Cx<'_, Pending>) {
        if cx.now < self.paused_until {
            let wait = self.paused_until - cx.now;
            let error = safe_cex_engine::fresh_positions::rate_limited(FRESH_PAUSED, wait);
            for key in 0..CURRENCIES.len() as u8 {
                self.account
                    .fresh_positions
                    .failed(cx, key, u32::MAX, &error);
            }
            return;
        }
        if self.account.pending == 0 {
            if let Some(timer) = self.account.refresh.take() {
                cx.clear_timer(timer);
            }
            self.account_cycle(cx);
        }
    }
    fn currency_read_current(&self, read: &Background<Request>) -> bool {
        read.native.cycle == self.account.cycle
            && self.account.pending & (1 << read.native.currency) != 0
            && self.account.reads[read.native.currency].as_ref() == Some(read.read.context())
    }
    pub(crate) fn currency_read_delivery(
        &self,
        cx: &Cx<'_, Pending>,
        read: &Background<Request>,
    ) -> Result<(), ReadError> {
        if !self.currency_read_current(read) {
            return Err(ReadError::Revoked);
        }
        cx.validate_background_read_http_delivery(read.read.context())
    }
    pub(crate) fn account_read_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: Background<Request>,
        response: Response<'_>,
    ) {
        let current = self.currency_read_current(&read);
        let _ = cx.finish_http_context(read.read.context());
        if current {
            self.account.reads[read.native.currency] = None;
            self.account_response(cx, read.native, response);
        }
    }
    pub(crate) fn account_read_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: Background<Request>,
        error: &str,
    ) {
        let current = self.currency_read_current(&read);
        let _ = cx.finish_http_context(read.read.context());
        if current {
            self.account.reads[read.native.currency] = None;
            self.account_failed(cx, read.native, error);
        }
    }
    /// No wallet is a read with nothing in it: neither listed nor waited for. While a position
    /// in that currency is stored the answer contradicts it, so the read counts as failed.
    pub(crate) fn account_read_no_wallet(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: Background<Request>,
    ) {
        let currency = read.native.currency;
        if holds_position(cx, currency) {
            self.account_read_failed(cx, read, "no wallet, but a position is open");
            return;
        }
        let current = self.currency_read_current(&read);
        let _ = cx.finish_http_context(read.read.context());
        if !current {
            return;
        }
        self.account.reads[currency] = None;
        self.account.read_error = None;
        let request = read.native;
        let slice = &mut self.account.slices[currency];
        if request.write_revision == self.account.write_revision
            && request.slice_revision == slice.revision
        {
            slice.balance = None;
            slice.no_wallet = true;
            slice.misses = 0;
            slice.revision += 1;
            cx.store.set_positions(cx.store.positions().to_vec());
            self.reconcile_slice(cx, currency, request.position_observation, Vec::new());
            self.account_publish_balance(cx);
            let (key, cycle) = (currency as u8, request.cycle as u32);
            self.account.fresh_positions.committed(cx, key, cycle, &[]);
        }
        self.account_finish(cx, currency, false);
    }
    /// `currency`'s list landed, asked for at `observation` and showing all but `missing`.
    fn reconcile_slice(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        currency: usize,
        observation: u64,
        missing: Vec<String>,
    ) {
        let slice = &mut self.account.slices[currency];
        slice.positions_missing = missing;
        slice.positions_clean = observation == self.account.position_observation;
        let slices = &self.account.slices;
        let missing: Vec<String> = slices
            .iter()
            .flat_map(|slice| slice.positions_missing.iter().cloned())
            .collect();
        cx.store.reconcile_positions_part(
            slices.iter().all(|slice| slice.positions_clean),
            &missing,
            CURRENCIES[currency],
            &CURRENCIES,
        );
    }
    /// A read of `currency` failed or went unanswered; one read before keeps its last value.
    fn account_missed(&mut self, cx: &mut Cx<'_, Pending>, currency: usize) {
        let slice = &mut self.account.slices[currency];
        if slice.balance.is_none() {
            slice.misses = slice.misses.saturating_add(1);
            self.account_publish_balance(cx);
        }
    }
    fn orders_read_current(&self, read: &Background<OrdersRead>) -> bool {
        self.account
            .reconcile
            .get(&read.native.symbol)
            .is_some_and(|entry| {
                entry.reading && entry.context.as_ref() == Some(read.read.context())
            })
    }
    pub(crate) fn orders_read_delivery(
        &self,
        cx: &Cx<'_, Pending>,
        read: &Background<OrdersRead>,
    ) -> Result<(), ReadError> {
        if !self.orders_read_current(read) {
            return Err(ReadError::Revoked);
        }
        cx.validate_background_read_http_delivery(read.read.context())
    }
    pub(crate) fn orders_background_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: Background<OrdersRead>,
        body: &str,
    ) {
        let current = self.orders_read_current(&read);
        if current {
            self.account
                .reconcile
                .get_mut(&read.native.symbol)
                .expect("current read")
                .context = None;
            self.orders_read_response(cx, read.native, read.read.context(), body);
        }
        let _ = cx.finish_http_context(read.read.context());
    }
    pub(crate) fn orders_background_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: Background<OrdersRead>,
        error: &str,
    ) {
        let current = self.orders_read_current(&read);
        let _ = cx.finish_http_context(read.read.context());
        if current {
            self.account
                .reconcile
                .get_mut(&read.native.symbol)
                .expect("current read")
                .context = None;
            self.orders_read_failed(cx, read.native, error);
        }
    }
    pub(crate) fn account_item(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &mut Request,
        item: &str,
    ) {
        if request.cycle != self.account.cycle {
            return;
        }
        // A bad row keeps its positions' stored copies and never blocks the slice's balance,
        // unless it is owned on a market that unsettled discovery may still list.
        cx.store.invalidate_positions();
        self.account.slices[request.currency].positions_clean = false;
        let Ok(row) = serde_json::from_str::<PositionRow<'_>>(item) else {
            let currency = CURRENCIES[request.currency];
            let stored = cx.store.positions().iter().any(|p| {
                cx.store
                    .market(&p.symbol)
                    .is_some_and(|m| m.quote == currency)
            });
            log_skip(
                cx,
                &mut self.account.skip_logged,
                format!("{currency}:"),
                if stored { Level::Warn } else { Level::Error },
                "Phemex skipped an unreadable position row",
            );
            request.positions.reject(None);
            return;
        };
        let symbol = row.symbol.to_ascii_uppercase();
        let Some(market) = cx.store.market(&symbol) else {
            if row.size != 0.0 && self.discovery_settled() {
                let message = format!("Phemex skipped {symbol} position on an unavailable market");
                request.reject(
                    cx,
                    &mut self.account.skip_logged,
                    &symbol,
                    row.size,
                    &symbol,
                    message,
                );
            } else if row.size != 0.0 {
                cx.notice(
                    Level::Warn,
                    code::SNAPSHOT_DISCARDED,
                    "Phemex owned position market unavailable; preserving previous snapshot",
                );
                request.hold = true;
            }
            return;
        };
        if market.quote != CURRENCIES[request.currency]
            || (!row.currency.is_empty() && row.currency != CURRENCIES[request.currency])
        {
            let message = format!("Phemex skipped {symbol} position with mismatched settlement");
            request.reject(
                cx,
                &mut self.account.skip_logged,
                &symbol,
                row.size,
                "",
                message,
            );
            return;
        }
        let prior = request
            .contexts
            .get(row.symbol.as_ref())
            .copied()
            .or_else(|| self.account.context(&row.symbol.to_ascii_uppercase()));
        let Some((context, position)) = row.map(cx.store, prior) else {
            let message = format!("Phemex skipped unmappable {symbol} position row");
            request.reject(
                cx,
                &mut self.account.skip_logged,
                &symbol,
                row.size,
                "",
                message,
            );
            return;
        };
        request
            .versions
            .insert(position_key(&row, context), row.transact_time_ns);
        request
            .contexts
            .insert(row.symbol.to_ascii_uppercase(), context);
        if let Some(position) = position {
            request.positions.push(position);
        }
    }
    /// A symbol-scoped position read: the row's context, or at least its mode
    /// when a never-traded row carries no usable leverage.
    pub(crate) fn install_symbol_mode(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: &str,
        body: &str,
    ) {
        #[derive(Deserialize)]
        struct Positions<'a> {
            #[serde(borrow)]
            data: PositionsData<'a>,
        }
        #[derive(Deserialize)]
        struct PositionsData<'a> {
            #[serde(borrow)]
            positions: Vec<PositionRow<'a>>,
        }
        let Ok(parsed) = serde_json::from_str::<Positions<'_>>(body) else {
            return;
        };
        let Some(row) = parsed
            .data
            .positions
            .iter()
            .find(|row| row.symbol.eq_ignore_ascii_case(symbol))
        else {
            return;
        };
        if let Some((context, _)) = row.map(cx.store, self.account.context(symbol)) {
            self.account.install_context(cx, symbol, context, false);
        } else if let Some(mode) = match row.pos_mode.as_ref() {
            "Hedged" => Some(PositionMode::Hedged),
            "OneWay" => Some(PositionMode::Oneway),
            _ => None,
        } {
            self.account
                .apply_settings(symbol, None, None, None, Some(mode));
        }
    }
    pub(crate) fn account_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        if request.cycle != self.account.cycle {
            return;
        }
        let Ok(envelope) = serde_json::from_str::<AccountEnvelope<'_>>(response.body) else {
            self.account_failed(cx, request, "invalid account envelope");
            return;
        };
        if !(200..300).contains(&response.status)
            || envelope.code != 0
            || envelope.data.account.currency != CURRENCIES[request.currency]
            || request.hold
            || envelope.data.account.used < 0.
        {
            self.account_failed(cx, request, "invalid account-position snapshot");
            return;
        }
        // The engine validates/streams the positions array, leaving an empty array in its envelope.
        if !matches!(envelope.data.positions.get(), "[]" | "null") {
            self.account_failed(cx, request, "account positions were not streamed");
            return;
        }
        let currency = request.currency;
        let read = request.cycle as u32;
        self.account.read_error = None;
        if request.write_revision == self.account.write_revision
            && request.slice_revision == self.account.slices[currency].revision
        {
            let rejected = request.positions.rejected() != 0;
            let (mut positions, slice): (Vec<_>, Vec<_>) =
                cx.store.positions().iter().cloned().partition(|p| {
                    cx.store
                        .market(&p.symbol)
                        .is_none_or(|m| m.quote != CURRENCIES[currency])
                });
            // A successful full slice also versions omissions. Keep exact native versions
            // for present rows: fresh authoritative REST may contain a long-lived position.
            let present: HashSet<_> = request
                .positions
                .rows()
                .iter()
                .map(|p| p.id.clone())
                .collect();
            let mut known: HashSet<_> = self.account.position_versions.keys().cloned().collect();
            known.extend(cx.store.positions().iter().map(|p| p.id.clone()));
            known.extend(request.versions.keys().cloned());
            for key in known {
                let symbol = key.split(':').next().unwrap_or(&key);
                if !cx
                    .store
                    .market(symbol)
                    .is_some_and(|m| m.quote == CURRENCIES[currency])
                    || !request.positions.allows_absence(&key)
                {
                    continue;
                }
                if present.contains(&key) {
                    self.account.position_absent.remove(&key);
                    self.account.position_versions.insert(
                        key.clone(),
                        request.versions.get(&key).copied().unwrap_or(0),
                    );
                } else {
                    let version = self
                        .account
                        .position_versions
                        .get(&key)
                        .copied()
                        .unwrap_or(0)
                        .max(request.versions.get(&key).copied().unwrap_or(0));
                    self.account.position_versions.insert(key.clone(), version);
                    self.account.position_absent.insert(key);
                }
            }
            // A clean slice re-arms its skip logs; otherwise only the symbols it mapped.
            let prefix = format!("{}:", CURRENCIES[currency]);
            self.account.skip_logged.rearm_namespace(
                &prefix,
                request.positions.rejected() == 0,
                request
                    .positions
                    .rows()
                    .iter()
                    .filter(|p| request.positions.allows_absence(&p.id))
                    .map(|p| p.symbol.as_str()),
            );
            let missing = request.positions.unproven().to_vec();
            positions.extend(request.positions.commit(slice, |p| p.id.clone()));
            cx.store.set_positions(positions);
            self.reconcile_slice(cx, currency, request.position_observation, missing);
            for (symbol, context) in request.contexts {
                self.account.install_context(cx, &symbol, context, true);
            }
            // Derived over the committed slice, retained copies included, as WS pushes do.
            let upnl = currency_upnl(cx, currency);
            self.account.slices[currency].no_wallet = false;
            self.account.slices[currency].misses = 0;
            self.account.slices[currency].balance = Some(Balance {
                // Account pushes use the same raw field and subtract this currency's UPnL.
                total: envelope.data.account.total - upnl,
                used: envelope.data.account.used,
                free: envelope.data.account.total - envelope.data.account.used,
                upnl,
            });
            self.account.slices[currency].revision += 1;
            self.account_publish_balance(cx);
            let key = currency as u8;
            if rejected {
                let error =
                    safe_cex_engine::VenueError::new("Phemex positions: a row could not be mapped");
                self.account.fresh_positions.unmapped(cx, key, read, &error);
            } else {
                self.account.fresh_positions.committed(cx, key, read, &[]);
            }
        }
        self.account_finish(cx, currency, false);
    }
    pub(crate) fn account_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        error: &str,
    ) {
        if request.cycle != self.account.cycle {
            return;
        }
        let currency = CURRENCIES[request.currency];
        self.account.slices[request.currency].positions_clean = false;
        cx.notice(
            Level::Warn,
            code::REQUEST_FAILED,
            format!("Phemex {currency} account read: {error}"),
        );
        let fresh = self.account.read_error.take().unwrap_or_else(|| {
            safe_cex_engine::VenueError::new(format!("Phemex {currency} positions: {error}"))
        });
        let (key, read) = (request.currency as u8, request.cycle as u32);
        self.account.fresh_positions.failed(cx, key, read, &fresh);
        self.account_missed(cx, request.currency);
        self.account_finish(cx, request.currency, true);
    }
    /// Lists each currency once it is read; the total, which marks the balance loaded, waits for
    /// all of them. An unread currency is never a zero (TEAL-1133): once its reads keep failing it
    /// is listed as NaN, no reading, so only its own markets wait. One with no wallet is left out.
    fn account_publish_balance(&self, cx: &mut Cx<'_, Pending>) {
        let mut total = Balance::default();
        let mut currencies = Vec::with_capacity(CURRENCIES.len());
        let read = cx.store.loaded().balance
            || self
                .account
                .slices
                .iter()
                .any(|slice| slice.balance.is_some());
        let mut waiting = false;
        for (index, slice) in self.account.slices.iter().enumerate() {
            let balance = if let Some(balance) = &slice.balance {
                total.total += balance.total;
                total.used += balance.used;
                total.free += balance.free;
                total.upnl += balance.upnl;
                balance.clone()
            } else if slice.no_wallet && !holds_position(cx, index) {
                continue;
            } else if read && (slice.no_wallet || slice.misses >= UNREAD_MISSES) {
                Balance {
                    total: f64::NAN,
                    used: f64::NAN,
                    free: f64::NAN,
                    upnl: f64::NAN,
                }
            } else {
                waiting = true;
                continue;
            };
            currencies.push(CurrencyBalance {
                currency: CURRENCIES[index].to_owned(),
                balance,
            });
        }
        if !waiting {
            total.upnl = (total.upnl * 100.).round() / 100.;
            cx.store.set_balance(total);
        } else if currencies.is_empty() {
            return;
        }
        currencies.sort_by(|a, b| a.currency.cmp(&b.currency));
        cx.store.set_currency_balances(currencies);
    }
    fn record_write_order(&mut self, row: &OrderRow<'_>, seen: bool) {
        self.account.note_legs(row, seen);
        if matches!(row.pos_side.as_ref(), "Long" | "Short" | "Merged") {
            self.account
                .order_sides
                .insert(row.order_id.to_string(), row.pos_side.to_string());
        }
        if row.version() > 0 {
            self.account
                .order_versions
                .insert(row.order_id.to_string(), row.version());
        }
        if row.terminal() {
            self.account
                .remember_terminal(row.order_id.to_string(), row.version());
        }
        self.account.order_revision += 1;
    }
    /// The answer to a placement of ours. `plain`: placed without a stop loss or take profit, so an
    /// answer that leaves them out needs no read.
    pub(crate) fn accept_write_order(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        row: &OrderRow<'_>,
        plain: bool,
    ) {
        self.record_write_order(row, plain);
        if let Some(orders) = row.orders(cx.now) {
            for order in with_held_legs(cx.store, row, orders) {
                cx.store.upsert_order(order);
            }
        }
    }
    pub(crate) fn is_account_feed(&self, feed: FeedId) -> bool {
        self.account.feed == Some(feed)
    }
    fn account_frame(&self, method: &str) -> Result<String, SocketError> {
        let id = self
            .account
            .next_id
            .get()
            .checked_add(1)
            .ok_or(SocketError::Capacity)?;
        self.account.next_id.set(id);
        Ok(format!(r#"{{"id":{id},"method":"{method}","params":[]}}"#))
    }
    pub(crate) fn account_socket_control(&self, text: &str) -> Control {
        #[derive(Deserialize)]
        struct Header<'a> {
            #[serde(default, deserialize_with = "optional_integer")]
            id: Option<u64>,
            #[serde(default, borrow)]
            error: Option<&'a RawValue>,
            #[serde(default, borrow)]
            result: Option<&'a RawValue>,
            #[serde(default, borrow)]
            method: &'a str,
        }
        let Ok(header) = serde_json::from_str::<Header<'_>>(text) else {
            return Control::Other;
        };
        if header.id == Some(999) {
            #[derive(Deserialize)]
            struct Auth<'a> {
                #[serde(borrow)]
                status: &'a str,
            }
            let success = header.error.is_none()
                && header
                    .result
                    .and_then(|r| serde_json::from_str::<Auth<'_>>(r.get()).ok())
                    .is_some_and(|r| r.status == "success");
            return Control::Auth(if success {
                AuthEvidence::Accepted
            } else {
                AuthEvidence::Rejected(auth_refusal(header.error))
            });
        }
        if header.method == "server.ping" || header.result.is_some_and(|r| r.get() == r#""pong""#) {
            Control::Pong
        } else {
            Control::Other
        }
    }
    pub(crate) fn account_socket_event(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        event: LifecycleEvent,
    ) -> Result<(), SocketError> {
        match event {
            LifecycleEvent::Opened(epoch) => {
                self.account.open = true;
                if let Some(credentials) = &self.credentials {
                    let recipe = crate::dispatch_signing::WsAuth::new(
                        credentials.clone(),
                        epoch.socket(),
                        999,
                    );
                    cx.send_signed(
                        epoch.socket(),
                        ControlFrame::authentication(recipe.unsigned()),
                        Box::new(recipe),
                    );
                    self.account.next_id.set(1200);
                    cx.send_after_socket_interests(
                        epoch.feed(),
                        self.account_frame("server.ping")?,
                    )?;
                }
            }
            LifecycleEvent::Authenticated { epoch, first: true } => {
                self.account.authenticated = true;
                // The list answers this subscription, so only a change after it makes the list
                // unsafe. One while the stream was dialling is already in it (TEAL-933).
                self.account.snapshot_revision = self
                    .trading
                    .settled()
                    .then_some(self.account.order_revision);
                self.account.unreadable_hold = false;
                cx.set_socket_interests(
                    epoch.feed(),
                    vec![Interest::from_wire_args("aop_p.subscribe")],
                )?;
                self.arm_order_snapshot_retry(cx);
            }
            LifecycleEvent::Ping(epoch) => cx.send(
                epoch.socket(),
                ControlFrame::heartbeat(self.account_frame("server.ping")?),
            ),
            LifecycleEvent::Reconnect(_) => self.connect_account_socket(cx)?,
            LifecycleEvent::Retired { .. } => {
                if let Some(timer) = self.account.snapshot_retry.take() {
                    cx.clear_timer(timer);
                }
                self.account.open = false;
                self.account.authenticated = false;
                self.account.snapshot = false;
            }
            LifecycleEvent::AuthFailure {
                evidence: AuthEvidence::Rejected(error),
                ..
            } => cx.notice_error(Level::Error, code::AUTH_REJECTED, &error),
            LifecycleEvent::AuthFailure { .. } => cx.notice(
                Level::Error,
                code::AUTH_REJECTED,
                "Phemex private websocket authentication rejected",
            ),
            LifecycleEvent::InterestsRefused { error, .. } => return Err(error),
            _ => {}
        }
        Ok(())
    }
    pub(crate) fn encode_account_interests(
        &self,
        subscribe: bool,
        interests: &[Interest],
        emit: &mut dyn FnMut(EncodedBatch) -> Result<(), SocketError>,
    ) -> Result<(), SocketError> {
        for interest in interests {
            if interest.key.as_ref() != "aop_p.subscribe"
                || interest.wire_args.as_ref() != "aop_p.subscribe"
            {
                return Err(SocketError::InvalidInterest);
            }
            emit(EncodedBatch {
                text: self.account_frame(if subscribe {
                    "aop_p.subscribe"
                } else {
                    "aop_p.unsubscribe"
                })?,
                covered_keys: vec![interest.key.clone()],
            })?;
        }
        Ok(())
    }
    pub(crate) fn account_message(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        socket: SocketId,
        text: &str,
    ) -> bool {
        let handled = self.account_private_frame(cx, socket, text);
        // Replacement evidence holds coverage even when its frame was refused before its orders landed.
        if !self.account.order_replacements.is_empty() {
            if !cx.store.orders_stale_everywhere() {
                cx.hold_order_coverage();
            }
            self.account.unreadable_hold = false;
            self.arm_order_snapshot_retry(cx);
        }
        handled
    }

    fn account_private_frame(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        socket: SocketId,
        text: &str,
    ) -> bool {
        if self
            .account
            .feed
            .and_then(|feed| cx.socket_epoch(feed))
            .map(|epoch| epoch.socket())
            != Some(socket)
        {
            return false;
        }
        #[derive(Deserialize)]
        struct PositionEvidence<'a> {
            #[serde(borrow, rename = "positions_p")]
            _positions: &'a serde_json::value::RawValue,
        }
        if serde_json::from_str::<PositionEvidence<'_>>(text).is_ok() {
            cx.store.invalidate_positions();
            self.account.position_observation += 1;
            for slice in &mut self.account.slices {
                slice.positions_clean = false;
            }
        }
        let Ok(message) = serde_json::from_str::<Message<'_>>(text) else {
            cx.notice(
                Level::Warn,
                code::STREAM_MALFORMED,
                "Phemex malformed private frame",
            );
            return true;
        };
        if message.id == Some(999)
            || message.method == "server.ping"
            || message.result.is_some_and(|r| r.get() == r#""pong""#)
        {
            return true;
        }
        if !self.account.authenticated {
            return true;
        }
        let has_data = message.orders_p.is_some()
            || message.positions_p.is_some()
            || message.accounts_p.is_some();
        if !has_data {
            return true;
        }
        cx.record_socket_topic(&["aop_p.subscribe"]);
        if message
            .sequence
            .is_some_and(|s| self.account.sequence.is_some_and(|previous| s <= previous))
        {
            return true;
        }
        let snapshot = message.kind == "snapshot";
        if snapshot && self.account.snapshot {
            // A finished order is final even in an ignored frame: it must not stay lost.
            if let Some(Ok(rows)) = message
                .orders_p
                .map(|r| serde_json::from_str::<Vec<OrderRow<'_>>>(r.get()))
            {
                let mut replacements = self.account.order_replacements.clone();
                let selection = select_replacement_rows(
                    &rows,
                    &self.account.order_versions,
                    &mut replacements,
                    snapshot,
                    cx.now,
                );
                forget_finished(cx, &rows, &self.account, &selection, snapshot);
            }
            cx.notice(
                Level::Warn,
                code::SNAPSHOT_DISCARDED,
                "Phemex duplicate private snapshot ignored",
            );
            return true;
        }
        let was_current = cx.store.loaded().orders && !cx.store.loaded().orders_stale;
        // Decode every row before mutating; malformed arrays cannot erase prior state.
        let orders = message
            .orders_p
            .map(|r| serde_json::from_str::<Vec<OrderRow<'_>>>(r.get()))
            .transpose();
        let positions = message
            .positions_p
            .map(|r| serde_json::from_str::<Vec<PositionRow<'_>>>(r.get()))
            .transpose();
        let accounts = message
            .accounts_p
            .map(|r| serde_json::from_str::<Vec<AccountRow<'_>>>(r.get()))
            .transpose();
        let orders = match orders {
            Ok(rows) => rows,
            Err(error) => {
                cx.notice(
                    Level::Warn,
                    code::STREAM_MALFORMED,
                    format!("Phemex invalid private orders: {error}"),
                );
                return true;
            }
        };
        let replacement_rows = orders
            .as_ref()
            .map_or_else(ReplacementRows::default, |rows| {
                select_replacement_rows(
                    rows,
                    &self.account.order_versions,
                    &mut self.account.order_replacements,
                    snapshot,
                    cx.now,
                )
            });
        if replacement_rows.unresolved {
            cx.hold_order_coverage();
            self.account.unreadable_hold = false;
            self.arm_order_snapshot_retry(cx);
        }
        let positions = match positions {
            Ok(rows) => rows,
            Err(error) => {
                cx.notice(
                    Level::Warn,
                    code::STREAM_MALFORMED,
                    format!("Phemex invalid private positions: {error}"),
                );
                return true;
            }
        };
        let accounts = match accounts {
            Ok(rows) => rows,
            Err(error) => {
                cx.notice(
                    Level::Warn,
                    code::STREAM_MALFORMED,
                    format!("Phemex invalid private accounts: {error}"),
                );
                return true;
            }
        };
        let mut unproven_orders = replacement_rows.unresolved;
        // Working rows the SDK cannot read: (id, symbol).
        let mut unreadable = Vec::<(String, String)>::new();
        let mut covered_versions = HashMap::<&str, bool>::new();
        for (index, row) in orders.iter().flatten().enumerate() {
            // A refused replace leaves its order resting: alone, it cannot cover it.
            if snapshot
                && row.replace_refused()
                && !(orders.iter().flatten())
                    .any(|other| other.order_id == row.order_id && !other.replace_refused())
            {
                covered_versions.entry(row.order_id.as_ref()).or_default();
            }
            if replacement_rows.skipped.contains(&index) {
                continue;
            }
            if cx.store.market(&row.symbol.to_ascii_uppercase()).is_none() {
                continue;
            }
            if snapshot && let Some(&known) = self.account.order_versions.get(row.order_id.as_ref())
            {
                let covered = covered_versions.entry(row.order_id.as_ref()).or_default();
                // A finished status proves the order ended even when its type is unreadable.
                *covered |= row.version() >= known
                    && !row.replaced_out()
                    && (!row.unrecognized() || row.terminal());
            }
            if !row.unrecognized()
                || (!snapshot && superseded_row(row, &self.account.order_versions))
            {
                continue;
            }
            unproven_orders |= !row.terminal();
            if !row.terminal() {
                unreadable.push((row.order_id.to_string(), row.symbol.to_ascii_uppercase()));
            }
            cx.notice(
                Level::Warn,
                code::ROW_SKIPPED,
                format!(
                    "Phemex skipped order {} with unsupported status {} or type {}",
                    row.order_id, row.status, row.kind
                ),
            );
        }
        let uncovered: Vec<&str> = covered_versions
            .into_iter()
            .filter(|(id, covered)| {
                !covered
                    && cx.store.order(id).is_some_and(|order| {
                        !matches!(order.status, OrderStatus::Canceled | OrderStatus::Closed)
                    })
            })
            .map(|(id, _)| id)
            .collect();
        unproven_orders |= !uncovered.is_empty();
        // Nothing but unreadable working rows keeps this frame from covering the account.
        let only_unreadable = !unreadable.is_empty()
            && !replacement_rows.unresolved
            && uncovered
                .iter()
                .all(|id| unreadable.iter().any(|(unread, _)| unread == id));
        for (id, symbol) in &unreadable {
            cx.order_unreadable(id, symbol);
        }
        if orders.as_ref().is_some_and(|rows| {
            rows.iter().enumerate().any(|(index, row)| {
                let symbol = row.symbol.to_ascii_uppercase();
                !replacement_rows.skipped.contains(&index)
                    && (symbol.ends_with("USDT") || symbol.ends_with("USDC"))
                    && (row.replaced_out()
                        || matches!(row.status(), None | Some(OrderStatus::Open)))
                    && cx.store.market(&symbol).is_none()
            })
        }) {
            cx.notice(
                Level::Warn,
                code::SNAPSHOT_DISCARDED,
                "Phemex working order market unavailable; preserving previous orders",
            );
            cx.hold_order_coverage();
            self.account.unreadable_hold = false;
            self.arm_order_snapshot_retry(cx);
            return true;
        }
        if orders.as_ref().is_some_and(|rows| {
            rows.iter().enumerate().any(|(index, row)| {
                !replacement_rows.skipped.contains(&index)
                    && cx.store.market(&row.symbol.to_ascii_uppercase()).is_some()
                    && !row.unrecognized()
                    && row.orders(cx.now).is_none()
            })
        }) {
            cx.notice(
                Level::Warn,
                code::SNAPSHOT_DISCARDED,
                "Phemex malformed order mapping; retaining store and private caches",
            );
            return true;
        }
        // Validate every known semantic mapping before granting snapshot authority or
        // consuming the sequence; a corrected retry with the same sequence must work.
        let mut staged_positions = Vec::new();
        let mut staged_contexts = HashMap::new();
        let mut staged_versions: HashMap<String, (u64, bool)> = HashMap::new();
        if let Some(rows) = positions {
            for row in rows {
                let symbol = row.symbol.to_ascii_uppercase();
                let Some(market) = cx.store.market(&symbol) else {
                    if row.size != 0.0 {
                        cx.notice(Level::Warn, code::SNAPSHOT_DISCARDED, "Phemex owned position market unavailable; preserving previous snapshot");
                        return true;
                    }
                    continue;
                };
                let Some(currency) = CURRENCIES.iter().position(|c| *c == market.quote) else {
                    continue;
                };
                if let Some(confirmed) = self.account.confirmed_modes.get(&symbol) {
                    let conflicting_mode = match row.pos_mode.as_ref() {
                        "Hedged" => *confirmed != PositionMode::Hedged,
                        "OneWay" => *confirmed != PositionMode::Oneway,
                        _ => false,
                    };
                    let conflicting_side = match confirmed {
                        PositionMode::Hedged => row.pos_side == "Merged",
                        PositionMode::Oneway => matches!(row.pos_side.as_ref(), "Long" | "Short"),
                    };
                    // Delayed stream rows cannot supersede a confirmed mode write.
                    // The next account read started after that ACK resolves authority.
                    if conflicting_mode || conflicting_side {
                        continue;
                    }
                }
                let prior = staged_contexts
                    .get(&symbol)
                    .copied()
                    .or_else(|| self.account.context(&symbol));
                // A bad row keeps the store's copy; the rest of the frame still applies.
                let Some((context, position)) = row.map(cx.store, prior) else {
                    cx.notice(
                        Level::Warn,
                        code::ROW_SKIPPED,
                        format!("Phemex skipped unmappable {symbol} position row"),
                    );
                    continue;
                };
                if !row.currency.is_empty() && row.currency != CURRENCIES[currency] {
                    cx.notice(
                        Level::Warn,
                        code::ROW_SKIPPED,
                        format!("Phemex skipped {symbol} position with mismatched settlement"),
                    );
                    continue;
                }
                let version = if row.transact_time_ns > 0 {
                    row.transact_time_ns
                } else {
                    message.timestamp
                };
                let key = position_key(&row, context);
                let staged_version = staged_versions.get(&key).copied();
                let present = staged_version
                    .map_or_else(|| cx.store.position(&key).is_some(), |(_, absent)| !absent);
                let (last, absent) = staged_version.unwrap_or_else(|| {
                    (
                        self.account
                            .position_versions
                            .get(&key)
                            .copied()
                            .unwrap_or(0),
                        self.account.position_absent.contains(&key)
                            || cx.store.position(&key).is_none(),
                    )
                });
                // Simulate accepted rows before advancing sequence or publishing any
                // authority. Rejected rows cannot supply another leg's context.
                if (position.is_some() && absent && version <= last)
                    || (version == 0 && present && last > 0)
                    || (version > 0 && version < last)
                    || cx.store.position(&key).is_some_and(|position| {
                        position
                            .last_update
                            .is_some_and(|time| version > 0 && (version as f64 / 1e6) < time)
                    })
                {
                    continue;
                }
                staged_versions.insert(
                    key.clone(),
                    (
                        if position.is_some() {
                            version
                        } else {
                            last.max(version)
                        },
                        position.is_none(),
                    ),
                );
                staged_contexts.insert(symbol, context);
                staged_positions.push((row, currency, context, position, version, key, last));
            }
        }
        if accounts.as_ref().is_some_and(|rows| {
            rows.iter()
                .any(|row| CURRENCIES.contains(&row.currency.as_ref()) && row.used < 0.)
        }) {
            cx.notice(
                Level::Warn,
                code::ROW_SKIPPED,
                "Phemex skipped an invalid account row; applying the rest of the frame",
            );
        }
        if snapshot
            && orders.is_some()
            && let Err(error) = cx.complete_socket_snapshot()
        {
            cx.notice(
                Level::Warn,
                code::SNAPSHOT_DISCARDED,
                format!("Phemex private snapshot authority refused: {error:?}"),
            );
            return true;
        }
        if let Some(sequence) = message.sequence {
            self.account.sequence = Some(sequence);
        }
        if let Some(rows) = orders {
            // Unsafe for any reason but its rows: a write, or a change since the login.
            let settled_list = self.account.snapshot_revision == Some(self.account.order_revision)
                && self.trading.settled();
            // Working orders it cannot read hold their own symbols; it covers every other (TEAL-992).
            let held: Vec<String> = if snapshot && only_unreadable && settled_list {
                unreadable
                    .iter()
                    .map(|(_, symbol)| symbol.clone())
                    .collect()
            } else {
                Vec::new()
            };
            let safe_snapshot = snapshot && settled_list && (!unproven_orders || !held.is_empty());
            let mut staged = Vec::new();
            let mut legs_owed = Vec::new();
            for (index, row) in rows.iter().enumerate() {
                if cx.store.market(&row.symbol.to_ascii_uppercase()).is_none() {
                    continue;
                }
                if replacement_rows.skipped.contains(&index) {
                    if !snapshot {
                        self.account_fill(cx, row, order_row_version(row, message.timestamp));
                    }
                    continue;
                }
                if row.unrecognized() || row.replaced_out() {
                    // Executions stand alone. A covering snapshot stages only rows it maps:
                    // an unreadable working row already left it unsafe, and a terminal one ends the order.
                    // An older native version cannot end the order, as for a readable row, nor
                    // can an older working row make the list stale.
                    let superseded = superseded_row(row, &self.account.order_versions);
                    let version = order_row_version(row, message.timestamp);
                    if !snapshot {
                        self.account_fill(cx, row, version);
                    }
                    if row.terminal() {
                        if unreadable_end_admitted(row, &self.account.order_versions, snapshot) {
                            self.end_unreadable_order(cx, row, version);
                        }
                    } else if !snapshot && row.unrecognized() && !superseded {
                        // It can still rest, as in a snapshot: the list no longer covers it.
                        if was_current {
                            self.account.unreadable_hold = true;
                        }
                        cx.hold_order_coverage_on(&row.symbol.to_ascii_uppercase());
                        if self.account.unreadable_hold {
                            self.arm_unreadable_backstop(cx);
                        } else {
                            self.arm_order_snapshot_retry(cx);
                        }
                    }
                    continue;
                }
                let mapped = row.orders(cx.now).expect("validated order row");
                let mapped = with_held_legs(cx.store, row, mapped);
                if snapshot && !safe_snapshot && cx.store.order(&row.order_id).is_some() {
                    continue;
                }
                let version = order_row_version(row, message.timestamp);
                if !snapshot {
                    self.account_fill(cx, row, version);
                    if (row.cumulative().is_some() || row.leaves().is_some())
                        && self
                            .account
                            .uncertain_fills
                            .get(row.order_id.as_ref())
                            .is_some_and(|(_, time)| version >= *time)
                    {
                        self.account.uncertain_fills.remove(row.order_id.as_ref());
                    }
                }
                if !safe_snapshot
                    && version <= self.account.terminal_floor
                    && self.account.terminal_floor > 0
                {
                    continue;
                }
                let native_version = row.version();
                if self
                    .account
                    .order_versions
                    .get(row.order_id.as_ref())
                    .is_some_and(|last| native_version > 0 && native_version < *last)
                {
                    continue;
                }
                if self.account.terminals.contains_key(row.order_id.as_ref()) {
                    // A status-only cancel ack may precede the terminal frame
                    // that reports its cumulative fill.
                    let primary = &mapped[0];
                    if !snapshot
                        && version > 0
                        && let Some(qty) = primary
                            .extra
                            .as_ref()
                            .and_then(|e| e.filled_in_placement_units)
                        && let Some(mut order) = cx.store.order(&primary.id).cloned()
                        && matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
                        && order.symbol == primary.symbol
                        && order.amount == primary.amount
                        && primary
                            .client_order_id
                            .as_ref()
                            .is_none_or(|id| order.client_order_id.as_ref() == Some(id))
                        && (order.status != primary.status
                            || order
                                .extra
                                .as_ref()
                                .and_then(|e| e.filled_in_placement_units)
                                != Some(qty))
                        && crate::account_wire::record_final_limit_fill(
                            &mut order,
                            primary.status,
                            qty,
                        )
                    {
                        if native_version > 0 {
                            self.account
                                .order_versions
                                .insert(primary.id.clone(), native_version);
                        }
                        cx.store.upsert_order(order);
                    }
                    continue;
                }
                if !snapshot {
                    self.account
                        .order_replacements
                        .remove(row.order_id.as_ref());
                }
                let was_unreadable = !snapshot && cx.order_readable(&row.order_id);
                if native_version > 0 {
                    self.account
                        .order_versions
                        .insert(row.order_id.to_string(), native_version);
                }
                if matches!(row.pos_side.as_ref(), "Long" | "Short" | "Merged") {
                    self.account
                        .order_sides
                        .insert(row.order_id.to_string(), row.pos_side.to_string());
                }
                // It may have gained or lost one since: only the list can tell.
                if self.account.note_legs(row, false) {
                    legs_owed.push(row.symbol.to_ascii_uppercase());
                }
                if row.terminal() {
                    self.account
                        .remember_terminal(row.order_id.to_string(), version);
                }
                if safe_snapshot {
                    staged.extend(mapped.into_iter().filter(|o| o.status == OrderStatus::Open));
                } else {
                    let named: Vec<String> = mapped.iter().map(|o| o.id.clone()).collect();
                    for order in mapped {
                        cx.store.upsert_order(order);
                    }
                    // A terminal row may not repeat its TP/SL; the legs do not outlive it anyway.
                    // Nor does a leg kept while its order was unreadable, once a row leaves it out.
                    if row.terminal() || was_unreadable {
                        for suffix in ["__stop_loss", "__take_profit"] {
                            let leg = format!("{}{suffix}", row.order_id);
                            if !row.terminal() && named.contains(&leg) {
                                continue;
                            }
                            if cx
                                .store
                                .order(&leg)
                                .is_some_and(|o| o.status == OrderStatus::Open)
                            {
                                cx.store.set_order_status(&leg, OrderStatus::Canceled);
                            }
                        }
                    }
                }
            }
            if safe_snapshot {
                // Execution events share the frame: a later Filled ends an earlier partial row,
                // and the newest row of an order wins.
                let mut newest = HashSet::new();
                staged.reverse();
                staged.retain(|order: &Order| {
                    !self.account.terminals.contains_key(&order.id)
                        && newest.insert(order.id.clone())
                });
                staged.reverse();
                self.note_unconfirmed_snapshot_rows(cx, &staged);
                // It names every working order, so a stored one it leaves out is gone, on a held
                // symbol too. Only the orders it names but cannot read keep their last known rows.
                let unread = |id: &str| {
                    let native = id.split("__").next().unwrap_or(id);
                    !self.account.terminals.contains_key(native)
                        && unreadable.iter().any(|(unread, _)| unread == native)
                };
                let kept: Vec<Order> = cx
                    .store
                    .orders()
                    .iter()
                    .filter(|order| {
                        !matches!(order.status, OrderStatus::Canceled | OrderStatus::Closed)
                            && unread(&order.id)
                            && !staged.iter().any(|row| row.id == order.id)
                    })
                    .cloned()
                    .collect();
                staged.extend(kept);
                let active: HashSet<_> = staged.iter().map(|o| o.id.as_str()).collect();
                self.account.order_versions.retain(|id, _| {
                    active.contains(id.as_str()) || self.account.terminals.contains_key(id)
                });
                self.account.order_replacements.clear();
                self.account
                    .order_sides
                    .retain(|id, _| active.contains(id.as_str()));
                self.account
                    .legs_unread
                    .retain(|id| active.contains(id.as_str()));
                cx.store.set_orders(staged);
                if let Some(timer) = self.account.snapshot_retry.take() {
                    cx.clear_timer(timer);
                }
                self.account.snapshot_retry_attempt = 0;
                self.account
                    .uncertain_fills
                    .retain(|id, _| unreadable.iter().any(|(unread, _)| unread == id));
                self.account.uncertainty_overflow &= !held.is_empty();
            }
            // An order the frame reports finished, a snapshot then dropping it, is not lost.
            forget_finished(cx, &rows, &self.account, &replacement_rows, snapshot);
            self.account.order_revision += 1;
            self.wake_replacements(cx);
            if snapshot {
                // A snapshot lists every working order: one it shows readable or not at all is gone.
                let still: Vec<&str> = unreadable.iter().map(|(id, _)| id.as_str()).collect();
                cx.unreadable_orders_listed(&still);
                self.account.unreadable_hold = !held.is_empty();
                if !safe_snapshot {
                    cx.store.set_orders_part(cx.store.orders().to_vec(), None);
                    cx.hold_order_coverage();
                    self.arm_order_snapshot_retry(cx);
                } else if !held.is_empty() {
                    held.iter()
                        .for_each(|symbol| cx.hold_order_coverage_on(symbol));
                    self.arm_unreadable_backstop(cx);
                }
                self.account.snapshot = true;
                self.orders_reconcile(cx);
            } else if !self.account.order_replacements.is_empty() {
                cx.hold_order_coverage();
                self.account.unreadable_hold = false;
                self.arm_order_snapshot_retry(cx);
            } else if self.account.unreadable_hold && !cx.has_unreadable_orders() {
                // The orders that held the list stale have ended: a new snapshot now covers it.
                self.account.unreadable_hold = false;
                self.arm_order_snapshot_retry(cx);
            } else if self.account.unreadable_hold {
                cx.release_readable_symbols();
            }
            let owed: Vec<_> = self
                .account
                .reconcile
                .iter()
                .filter(|(_, entry)| !entry.cancel.is_empty())
                .map(|(symbol, _)| symbol.clone())
                .collect();
            for symbol in owed {
                self.cancel_landed(cx, &symbol);
            }
            self.owe_order_reads(cx, &legs_owed);
            self.retire_late_subjects(cx, None);
            if (self.account.reconcile.values()).any(|entry| entry.landed(cx.store)) {
                self.orders_reconcile(cx);
            }
        }
        if message.positions_p.is_some() {
            for (row, currency, context, position, version, key, last) in staged_positions {
                if position.is_some() {
                    self.account.position_absent.remove(&key);
                    self.account.position_versions.insert(key.clone(), version);
                } else {
                    self.account.position_absent.insert(key.clone());
                    self.account
                        .position_versions
                        .insert(key, last.max(version));
                }
                self.account
                    .install_context(cx, &row.symbol.to_ascii_uppercase(), context, false);
                if let Some(mut position) = position {
                    if version > 0 {
                        position.last_update = Some(version as f64 / 1e6);
                    }
                    cx.store.upsert_position(position);
                } else {
                    let side = match row.pos_side.as_ref() {
                        "Long" => Some(PositionSide::Long),
                        "Short" => Some(PositionSide::Short),
                        _ => None,
                    };
                    let keep = cx
                        .store
                        .positions()
                        .iter()
                        .filter(|p| {
                            p.symbol != row.symbol.to_ascii_uppercase()
                                || side.is_some_and(|s| p.side != s)
                        })
                        .cloned()
                        .collect();
                    cx.store.set_positions(keep);
                }
                self.account.slices[currency].revision += 1;
                if let Some(balance) = &mut self.account.slices[currency].balance {
                    balance.upnl = currency_upnl(cx, currency);
                }
            }
            self.account_publish_balance(cx);
        }
        if let Some(rows) = accounts {
            for row in rows {
                let Some(currency) = CURRENCIES.iter().position(|c| *c == row.currency.as_ref())
                else {
                    continue;
                };
                // REST has no native account timestamp. Retain the latest observed
                // WS version across reads, rather than promoting the client clock.
                let last = self.account.slices[currency].last_timestamp;
                if row.used < 0. || (last > 0 && message.timestamp <= last) {
                    continue;
                }
                self.account.slices[currency].last_timestamp = message.timestamp;
                let upnl = currency_upnl(cx, currency);
                self.account.slices[currency].no_wallet = false;
                self.account.slices[currency].misses = 0;
                self.account.slices[currency].balance = Some(Balance {
                    used: row.used,
                    free: row.total - row.used,
                    total: row.total - upnl,
                    upnl,
                });
                self.account.slices[currency].revision += 1;
            }
            self.account_publish_balance(cx);
        }
        true
    }
    /// Placements on `symbols` ended with an unknown outcome; read their open
    /// orders no earlier than `not_before`. `lost` is the unanswered order, if any.
    pub(crate) fn orders_uncertain(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbols: Vec<String>,
        lost: Option<&Order>,
        not_before: f64,
    ) {
        self.note_uncertain_orders(symbols, lost, not_before);
        self.orders_reconcile(cx);
    }
    /// Only partly filled rows: a resting order with no execution needs no read per symbol.
    fn note_unconfirmed_snapshot_rows(&mut self, cx: &Cx<'_, Pending>, staged: &[Order]) {
        if cx.frame_fed() {
            return;
        }
        for order in staged.iter().filter(|order| order.filled > 0.0) {
            let entry = self
                .account
                .reconcile
                .entry(order.symbol.clone())
                .or_default();
            entry.generation += 1;
            entry.unconfirmed.push(order.id.clone());
        }
    }
    pub(crate) fn note_uncertain_orders(
        &mut self,
        symbols: Vec<String>,
        lost: Option<&Order>,
        not_before: f64,
    ) {
        for symbol in symbols {
            let entry = self.account.reconcile.entry(symbol.clone()).or_default();
            entry.generation += 1;
            entry.not_before = entry.not_before.max(not_before);
            entry.incomplete = 0;
            entry.abandoned = false;
            entry.amend_only = false;
            if let Some(id) = lost
                .filter(|order| order.symbol == symbol)
                .and_then(|order| order.client_order_id.clone())
            {
                entry.lost.push((id, entry.generation));
            } else {
                entry.unnamed = true;
            }
        }
    }
    /// A cancel-all on `symbol` was dispatched; a still-unknown placement may land later.
    pub(crate) fn orders_cancel_all(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        preflight: &safe_cex_engine::request_context::Preflight,
        symbol: &str,
    ) {
        let Some(entry) = self.account.reconcile.get_mut(symbol) else {
            return;
        };
        // An order the store already shows is covered by this cancel-all itself.
        let lost: Vec<_> = entry
            .lost
            .iter()
            .filter(|(id, _)| {
                !cx.store.orders().iter().any(|order| {
                    order.symbol == symbol && order.client_order_id.as_ref() == Some(id)
                })
            })
            .cloned()
            .collect();
        if lost.is_empty() {
            return;
        }
        let ids: Vec<_> = lost.iter().map(|(id, _)| id.as_str()).collect();
        cx.notice(
            Level::Warn,
            code::ORDERS_REPLACED,
            format!(
                "Phemex is still checking pending {symbol} orders {} after your cancellation request. Check your open orders.",
                ids.join_with(", ")
            ),
        );
        let covered = self.mint_late_subjects(cx, preflight, symbol, &lost);
        let entry = self
            .account
            .reconcile
            .get_mut(symbol)
            .expect("existing lost placement");
        for item in covered {
            if !entry.cancel.contains(&item) {
                entry.cancel.push(item);
            }
        }
    }
    /// Cancels live orders of lost placements a cancel-all already covered.
    /// A complete read proves every lost placement it postdates.
    fn cancel_late_orders(&mut self, cx: &mut Cx<'_, Pending>, read: &OrdersRead, complete: bool) {
        self.cancel_landed(cx, &read.symbol);
        if complete && let Some(entry) = self.account.reconcile.get_mut(&read.symbol) {
            entry
                .cancel
                .retain(|(_, generation)| *generation > read.generation);
            entry
                .lost
                .retain(|(_, generation)| *generation > read.generation);
        }
    }
    /// Frame-fed: a placement a cancel-all covered that the source's orders now
    /// show is canceled here, before `frame_ingested` stops tracking it.
    pub(crate) fn cancel_landed_from_frames(&mut self, cx: &mut Cx<'_, Pending>) {
        let owed: Vec<_> = self
            .account
            .reconcile
            .iter()
            .filter(|(_, entry)| !entry.cancel.is_empty())
            .map(|(symbol, _)| symbol.clone())
            .collect();
        for symbol in owed {
            self.cancel_landed(cx, &symbol);
        }
        self.retire_late_subjects(cx, None);
        self.expire_lost_from_frames(cx);
    }
    /// Cancels any stored order a cancel-all owes on `symbol`, however it arrived.
    fn cancel_landed(&mut self, cx: &mut Cx<'_, Pending>, symbol: &str) {
        let Some(entry) = self
            .account
            .reconcile
            .get_mut(symbol)
            .filter(|entry| !entry.cancel.is_empty())
        else {
            return;
        };
        let (mut late, mut handled, mut filled) = (Vec::new(), Vec::new(), Vec::new());
        for order in cx.store.orders() {
            let Some(client) = order.client_order_id.as_deref() else {
                continue;
            };
            if order.symbol != symbol
                || order.parent_id.is_some()
                || !entry.cancel.iter().any(|(id, _)| id == client)
            {
                continue;
            }
            let open = matches!(order.status, OrderStatus::Open | OrderStatus::Updating);
            if open {
                late.push(order.id.clone());
            }
            if order.filled > 0. {
                filled.push(format!("{} filled {}", order.id, order.filled));
            }
            if open || order.filled > 0. {
                handled.push(client.to_owned());
            }
        }
        entry.cancel.retain(|(id, _)| !handled.contains(id));
        if !filled.is_empty() {
            cx.notice(
                Level::Error,
                code::CHILD_LEG_FAILED,
                format!(
                    "Phemex order {} landed after cancel-all on {symbol}; check the position",
                    filled.join_with(", ")
                ),
            );
        }
        if !late.is_empty() {
            self.cancel_late(cx, symbol, late);
        }
    }
    /// Whether an untriggered stop is listed is unverified, so only plain limit rows are checked.
    fn read_resting_rows(&mut self, cx: &mut Cx<'_, Pending>) {
        self.account.resting_timer = Some(cx.set_timer(RESTING_ROWS_READ_MS));
        if cx.frame_fed() || !self.account.orders_ready() {
            self.account.resting_seen.clear();
            return;
        }
        let open: Vec<(String, String)> = (cx.store.orders().iter())
            .filter(|order| {
                order.kind == OrderType::Limit
                    && order.status == OrderStatus::Open
                    && order.parent_id.is_none()
            })
            .map(|order| (order.symbol.clone(), order.id.clone()))
            .collect();
        for (symbol, id) in &open {
            if !self.account.resting_seen.contains(id) {
                continue;
            }
            let entry = self.account.reconcile.entry(symbol.clone()).or_default();
            if entry.reading || entry.abandoned {
                continue;
            }
            if entry.resting.is_empty() {
                entry.generation += 1;
            }
            entry.resting.push(id.clone());
        }
        self.account.resting_seen = open.into_iter().map(|(_, id)| id).collect();
        self.orders_reconcile(cx);
    }
    pub(crate) fn reconcile_uncertain_orders(&mut self, cx: &mut Cx<'_, Pending>) {
        self.settle_retired_trading(cx);
        if self.account.reconcile_timer.is_none() {
            self.orders_reconcile(cx);
        }
    }

    /// Starts each owed read once it is due and no placement on that symbol is in flight.
    pub(crate) fn orders_reconcile(&mut self, cx: &mut Cx<'_, Pending>) {
        // Frame-fed: the source's orders settle an unknown outcome; nothing is read here.
        if self.credentials.is_none() || cx.frame_fed() {
            return;
        }
        if let Some(timer) = self.account.reconcile_timer.take() {
            cx.clear_timer(timer);
        }
        let mut due = Vec::new();
        let mut wake: Option<f64> = None;
        for (symbol, read) in &self.account.reconcile {
            if read.reading || read.abandoned || self.trading.placing(symbol) {
                continue;
            }
            // The wait only covers an order that may still land; one already seen is read now.
            let not_before = if read.landed(cx.store) {
                cx.now
            } else {
                read.not_before
            };
            let at = not_before.max(self.paused_until);
            if at <= cx.now {
                due.push((symbol.clone(), read.generation));
            } else {
                wake = Some(wake.map_or(at, |wake| wake.min(at)));
            }
        }
        if let Some(at) = wake {
            self.account.reconcile_timer = Some(cx.set_timer(at - cx.now));
        }
        for (symbol, generation) in due {
            if let Some(read) = self.account.reconcile.get_mut(&symbol) {
                read.reading = true;
            }
            let query = format!(
                "symbol={}",
                crate::trading::encode(self.native_symbol(&symbol))
            );
            let request = OrdersRead {
                symbol: symbol.clone(),
                generation,
                snapshot: cx.store.begin_orders_snapshot(),
                amended: self.account.reconcile[&symbol]
                    .amended
                    .iter()
                    .map(|(id, _)| id.clone())
                    .collect(),
            };
            let read = match self.background_read(
                cx,
                ReadRole::Primary {
                    reason: PrimaryReason::PostUnknownOrderRead,
                    scope: None,
                },
            ) {
                Ok(read) => read,
                Err(error) => {
                    self.orders_read_failed(cx, request, &error.message);
                    continue;
                }
            };
            self.account
                .reconcile
                .get_mut(&symbol)
                .expect("reserved read")
                .context = Some(read.context().clone());
            let path = "/g-orders/activeList";
            let queued = read.queue(
                cx,
                ReadRequest {
                    method: Method::Get,
                    url: format!("{}{path}?{query}", self.rest()),
                    body: None,
                    stream: None,
                },
                |identity| {
                    Box::new(crate::dispatch_signing::Http::new(
                        identity.clone(),
                        self.options.testnet,
                        Method::Get,
                        path.into(),
                        query,
                        None,
                    ))
                },
                |read| {
                    Pending::Orders(Background {
                        read,
                        native: request,
                    })
                },
            );
            if let Err((Pending::Orders(read), error)) = queued {
                self.orders_background_failed(cx, read, &error.read_venue_error().message);
            }
        }
    }
    pub(crate) fn orders_read_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut read: OrdersRead,
        context: &ReadContext,
        body: &str,
    ) {
        let Ok(envelope) = serde_json::from_str::<OrdersEnvelope<'_>>(body) else {
            self.orders_read_failed(cx, read, "malformed open-order envelope");
            return;
        };
        // Before this response's own writes: whether the stream changed the
        // symbol after the read went out, so its census is older than the rows.
        // A refusal of the whole read (a newer snapshot) outran it too.
        let outran = cx
            .orders_read_refusals(
                safe_cex_engine::order_read_cover::OrderReadScope::Symbols(&[&read.symbol]),
                |_| true,
                &[],
            )
            .is_none_or(|refused| !refused.is_empty());
        let data = envelope
            .data
            .map(RawValue::get)
            .unwrap_or("null")
            .trim_start();
        // Phemex answers an empty open-order list with 10002 OM_ORDER_NOT_FOUND.
        let rows = match envelope.code {
            10002 if data == "null" => Some(vec![]),
            0 if data.starts_with('[') => serde_json::from_str::<Vec<&RawValue>>(data).ok(),
            0 => serde_json::from_str::<OrdersPage<'_>>(data)
                .ok()
                .map(|page| page.rows),
            _ => None,
        };
        let Some(rows) = rows else {
            let error = format!("open-order read failed with code {}", envelope.code);
            self.orders_read_failed(cx, read, &error);
            return;
        };
        let mut complete = true;
        // Another symbol's rows: the answer is not this symbol's list.
        let mut foreign = false;
        let mut published = Vec::new();
        let mut listed = HashSet::new();
        let mut amended_prices = HashMap::new();
        let list_len = rows.len();
        for raw in rows {
            let Ok(row) = serde_json::from_str::<OrderRow<'_>>(raw.get()) else {
                cx.notice(
                    Level::Warn,
                    code::ROW_SKIPPED,
                    format!(
                        "Phemex skipped an unreadable {} open-order row",
                        read.symbol
                    ),
                );
                complete = false;
                continue;
            };
            if row.symbol.to_ascii_uppercase() != read.symbol {
                foreign = true;
                continue;
            }
            if row.terminal() || row.replaced_out() || row.replace_refused() {
                continue;
            }
            listed.insert(row.order_id.to_string());
            if row.unrecognized() {
                cx.notice(
                    Level::Warn,
                    code::ROW_SKIPPED,
                    format!(
                        "Phemex skipped open order {} with unsupported status {} or type {}",
                        row.order_id, row.status, row.kind
                    ),
                );
                complete = false;
                continue;
            }
            let Some(orders) = row.orders(cx.now) else {
                cx.notice(
                    Level::Warn,
                    code::ROW_SKIPPED,
                    format!("Phemex skipped unmappable open order {}", row.order_id),
                );
                complete = false;
                continue;
            };
            if read.amended.iter().any(|id| *id == *row.order_id)
                && let Some(order) = orders.iter().find(|order| *order.id == *row.order_id)
            {
                amended_prices.insert(order.id.clone(), (order.clone(), row.version()));
            }
            // A list older than the row that left them out may not show what changed.
            if !outran && self.account.legs_unread(&row.order_id) && row.names_legs() {
                self.fill_legs(cx, &row, &orders);
            }
            // The private stream stays authoritative for every order it already reported.
            if cx.store.order(&row.order_id).is_some()
                || published
                    .iter()
                    .any(|order: &Order| order.id == row.order_id)
                || self.account.terminals.contains_key(row.order_id.as_ref())
            {
                continue;
            }
            published.extend(orders);
            self.record_write_order(&row, false);
        }
        let receipt = if self.has_late_subjects(&read.symbol) && cx.store.loaded().orders {
            read.snapshot.take().and_then(|token| {
                // One symbol's rows: never the whole account listed again.
                let part = Some(("", &["account"][..]));
                cx.commit_repair_snapshot(context, [token], part, |current| {
                    let mut merged = current.to_vec();
                    for order in &published {
                        if let Some(old) = merged.iter_mut().find(|old| old.id == order.id) {
                            *old = order.clone();
                        } else {
                            merged.push(order.clone());
                        }
                    }
                    merged
                })
            })
        } else {
            None
        };
        if receipt.is_none()
            && !self.commit_orders_read(
                cx,
                &read.symbol,
                &published,
                &listed,
                (complete, !foreign),
                list_len,
            )
        {
            for order in published {
                cx.store.upsert_order(order);
            }
        }
        if complete && let Some(receipt) = &receipt {
            self.retire_late_subjects(cx, Some((&read.symbol, read.generation, receipt)));
        }
        self.cancel_late_orders(cx, &read, complete);
        if !outran {
            self.apply_amend_census(cx, &read, &amended_prices);
            self.wake_moved_stops(cx, Some((&read, &amended_prices)));
        } else {
            self.amend_census_outran(cx, &read);
        }
        let symbol = read.symbol.clone();
        if !complete {
            let Some(entry) = self.account.reconcile.get_mut(&symbol) else {
                return;
            };
            entry.incomplete += 1;
            if entry.incomplete < INCOMPLETE_READS {
                self.orders_read_failed(cx, read, "incomplete open-order read");
                return;
            }
            // Retrying cannot fix a row this engine cannot map, and skipping it
            // could hide the lost placement; stay fenced and say so once.
            entry.reading = false;
            entry.abandoned = true;
            let owed = std::mem::take(&mut entry.amended);
            Self::amend_unconfirmed(cx, &symbol, owed.into_iter().map(|(id, _)| id));
            self.wake_moved_stops(cx, None);
            cx.notice(Level::Error, code::CHILD_LEG_FAILED,
                format!(
                    "Phemex {symbol} open orders include rows this engine cannot read; \
                     an order from the unknown placement may stay open, cancel those orders individually"
                ),
            );
            self.orders_reconcile(cx);
            return;
        }
        if let Some(entry) = self.account.reconcile.get_mut(&symbol) {
            entry.reading = false;
            if outran {
                // Its absences prove nothing: the rows stay owed, read again on the
                // failure backoff, and a clean read removes the genuinely gone ones.
                entry.generation += 1;
                entry.failures = entry.failures.saturating_add(1);
                let wait =
                    cx.jittered(Backoff::new(1_000.0, 5, f64::INFINITY).delay(entry.failures));
                entry.not_before = entry.not_before.max(cx.now + wait);
            } else {
                entry.failures = 0;
            }
            let (mut gone, resting) = if outran {
                (Vec::new(), Vec::new())
            } else {
                let unconfirmed = std::mem::take(&mut entry.unconfirmed);
                (unconfirmed, std::mem::take(&mut entry.resting))
            };
            if list_len < RESTING_LIST_MAX_ROWS {
                gone.extend(resting);
            }
            for id in gone.iter().filter(|id| !listed.contains(*id)) {
                let version = self.account.order_versions.get(id).copied().unwrap_or(0);
                self.account.remember_terminal(id.clone(), version);
                cx.store.remove_orders(&[id.as_str()]);
            }
        }
        if !self.trading.placing(&symbol) {
            cx.orders_reconciled(Some(&symbol));
            if let Some(entry) = self.account.reconcile.get_mut(&symbol)
                && entry.generation == read.generation
            {
                if !entry.amended.is_empty() {
                    entry.amend_unproven += 1;
                }
                if entry.amended.is_empty() || entry.amend_unproven >= AMEND_UNPROVEN_READS {
                    let owed = std::mem::take(&mut entry.amended);
                    self.account.reconcile.remove(&symbol);
                    Self::amend_unconfirmed(cx, &symbol, owed.into_iter().map(|(id, _)| id));
                } else {
                    // A read that could not prove an amended order's price owes another,
                    // on its own backoff: a clean read zeroes `failures`.
                    entry.generation += 1;
                    let wait = cx.jittered(
                        Backoff::new(1_000.0, 5, f64::INFINITY).delay(entry.amend_unproven),
                    );
                    entry.not_before = entry.not_before.max(cx.now + wait);
                    let generation = entry.generation;
                    for (_, owed) in &mut entry.amended {
                        *owed = generation;
                    }
                }
            }
        }
        self.orders_reconcile(cx);
    }
    /// Commits a read's rows with the cover its send time proves: the symbol's rows,
    /// less those it shows gone, plus the ones it found. A read that is not
    /// complete, or not this symbol's list (`proves`), commits them with no cover. False when the stream changed
    /// the symbol after the read went out: its rows stand, and the read proves nothing.
    fn commit_orders_read(
        &self,
        cx: &mut Cx<'_, Pending>,
        symbol: &str,
        published: &[Order],
        listed: &HashSet<String>,
        (complete, proves): (bool, bool),
        list_len: usize,
    ) -> bool {
        let entry = self.account.reconcile.get(symbol);
        let cut = list_len >= RESTING_LIST_MAX_ROWS;
        let gone = |id: &String| {
            complete
                && !listed.contains(id)
                && entry.is_some_and(|entry| {
                    entry.unconfirmed.contains(id) || (!cut && entry.resting.contains(id))
                })
        };
        let mut rows: Vec<Order> = cx
            .store
            .orders()
            .iter()
            .filter(|order| order.symbol == symbol && !gone(&order.id))
            .cloned()
            .collect();
        rows.extend_from_slice(published);
        let unproven = if complete && proves && !cut {
            vec![]
        } else {
            vec![symbol.to_owned()]
        };
        cx.commit_orders_read(
            safe_cex_engine::order_read_cover::OrderReadScope::Symbols(&[symbol]),
            |_| true,
            rows,
            &unproven,
        )
        .is_some_and(|refused| refused.is_empty())
    }
    /// The stop loss and take profit of a listed order whose own rows left them out.
    fn fill_legs(&mut self, cx: &mut Cx<'_, Pending>, row: &OrderRow<'_>, orders: &[Order]) {
        let Some((listed, legs)) = orders.split_first() else {
            return;
        };
        if !(cx.store.order(&listed.id)).is_some_and(|order| order.status == OrderStatus::Open) {
            return;
        }
        cx.store.update_order(&listed.id, |order| {
            order.stop_loss = listed.stop_loss;
            order.take_profit = listed.take_profit;
        });
        for suffix in ["__stop_loss", "__take_profit"] {
            let id = format!("{}{suffix}", listed.id);
            if let Some(leg) = legs.iter().find(|leg| leg.id == id) {
                cx.store.upsert_order(leg.clone());
            } else if (cx.store.order(&id)).is_some_and(|leg| leg.status == OrderStatus::Open) {
                cx.store.set_order_status(&id, OrderStatus::Canceled);
            }
        }
        self.account.note_legs(row, true);
    }
    /// A refresh ask: each named symbol owes a read, paced as any other. One already
    /// owed is read after the ask anyway; one out when asked, the engine asks again.
    pub(crate) fn owe_order_reads(&mut self, cx: &mut Cx<'_, Pending>, symbols: &[String]) {
        let mut owed = false;
        for symbol in symbols.iter().filter(|symbol| !symbol.is_empty()) {
            match self.account.reconcile.get_mut(symbol) {
                // The ask is now owed this entry's read, not only its amends'.
                Some(entry) => entry.amend_only = false,
                None => {
                    self.account
                        .reconcile
                        .insert(symbol.clone(), Reconcile::default());
                    owed = true;
                }
            }
        }
        if owed {
            self.orders_reconcile(cx);
        }
    }
    /// A replace ack only means Phemex accepted the edit (`PendingReplace`), so it
    /// moves no row: a census 250 ms after the symbol's last ack, and a confirming one
    /// at 2 s, read it back. A burst of acks on a symbol shares both (TEAL-226).
    /// Frame-fed, nothing is read: the source's frames settle the accepted price.
    pub(crate) fn schedule_amend_census(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: &str,
        id: &str,
        price: f64,
    ) {
        if self.credentials.is_none() {
            return;
        }
        let accepted = AmendAccepted {
            symbol: symbol.to_owned(),
            price,
            deadline: cx.set_timer(AMEND_DEADLINE_MS),
            frame_fed: cx.frame_fed(),
        };
        if let Some(earlier) = self.account.amend_accepted.insert(id.to_owned(), accepted) {
            cx.clear_timer(earlier.deadline);
        }
        if cx.frame_fed() {
            return;
        }
        let burst = self
            .account
            .amend_census
            .entry(symbol.to_owned())
            .or_default();
        for timer in [burst.census.take(), burst.confirm.take()]
            .into_iter()
            .flatten()
        {
            cx.clear_timer(timer);
        }
        if !burst.ids.iter().any(|owed| owed == id) {
            burst.ids.push(id.to_owned());
        }
        burst.census = Some(cx.set_timer(AMEND_CENSUS_MS));
        burst.confirm = Some(cx.set_timer(AMEND_CONFIRM_MS));
    }
    /// Whether an amend's accepted price is still owed and not yet on the row: an edit
    /// that inherits the row's price would send the old one back.
    pub(crate) fn amend_price_unproven(&self, order: &Order) -> bool {
        self.account
            .amend_accepted
            .get(&order.id)
            .is_some_and(|accepted| {
                accepted.price != order.price && (accepted.frame_fed || self.amend_owed(&order.id))
            })
    }
    /// Frame-fed: a source frame that shows the accepted price, or ends the order,
    /// settles its amend.
    pub(crate) fn settle_frame_fed_amends(&mut self, cx: &mut Cx<'_, Pending>) {
        let settled: Vec<_> = (self.account.amend_accepted.iter())
            .filter(|(id, accepted)| {
                accepted.frame_fed
                    && (Self::amend_ended(cx, id)
                        || cx
                            .store
                            .order(id)
                            .is_some_and(|order| order.price == accepted.price))
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in settled {
            if let Some(accepted) = self.account.amend_accepted.remove(&id) {
                cx.clear_timer(accepted.deadline);
            }
        }
    }
    /// An accepted amend still unproven at its deadline is reported unconfirmed, and
    /// its census reads and edit wait retire. Other reconciliation work on the symbol stays.
    fn amend_deadline(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        let Some(id) = (self.account.amend_accepted.iter())
            .find(|(_, accepted)| accepted.deadline == timer)
            .map(|(id, _)| id.clone())
        else {
            return false;
        };
        let accepted = self
            .account
            .amend_accepted
            .remove(&id)
            .expect("found deadline");
        let owed = accepted.frame_fed || self.amend_owed(&id);
        let symbol = accepted.symbol;
        if let Some(burst) = self.account.amend_census.get_mut(&symbol) {
            burst.ids.retain(|owed| *owed != id);
            if burst.ids.is_empty()
                && let Some(burst) = self.account.amend_census.remove(&symbol)
            {
                for timer in [burst.census, burst.confirm].into_iter().flatten() {
                    cx.clear_timer(timer);
                }
            }
        }
        if let Some(entry) = self.account.reconcile.get_mut(&symbol) {
            entry.amended.retain(|(owed, _)| *owed != id);
            if entry.amend_only
                && entry.amended.is_empty()
                && entry.lost.is_empty()
                && entry.unconfirmed.is_empty()
                && entry.resting.is_empty()
                && entry.cancel.is_empty()
            {
                self.account.reconcile.remove(&symbol);
            }
        }
        let shown = cx
            .store
            .order(&id)
            .is_some_and(|order| order.price == accepted.price);
        if owed && !shown && !Self::amend_ended(cx, &id) {
            Self::amend_unconfirmed(cx, &symbol, std::iter::once(id));
        }
        true
    }
    /// Whether a moved stop's command still waits: its row shows neither the new trigger
    /// nor an end, and no open-order read asked for after the answer has listed it.
    pub(crate) fn stop_move_unproven(
        &self,
        cx: &Cx<'_, Pending>,
        id: &str,
        read: Option<AmendRead<'_>>,
    ) -> bool {
        let answered = read.is_some_and(|(read, listed)| {
            listed.contains_key(id)
                && (self.account.amend_census.get(&read.symbol))
                    .is_none_or(|burst| burst.census.is_none())
                && (self.account.reconcile.get(&read.symbol)).is_none_or(|entry| {
                    !(entry.amended.iter())
                        .any(|(owed, generation)| owed == id && *generation > read.generation)
                })
        });
        !answered
            && !Self::amend_ended(cx, id)
            && (cx.store.order(id)).is_some_and(|order| self.amend_price_unproven(order))
    }
    fn amend_owed(&self, id: &str) -> bool {
        self.account
            .amend_census
            .values()
            .any(|burst| burst.ids.iter().any(|owed| owed == id))
            || self
                .account
                .reconcile
                .values()
                .any(|entry| entry.amended.iter().any(|(owed, _)| owed == id))
    }
    /// Owes the symbol a read for its amended orders; one already out reads again after it.
    fn amend_census_due(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        let Some((symbol, burst)) = self
            .account
            .amend_census
            .iter_mut()
            .find(|(_, burst)| burst.census == Some(timer) || burst.confirm == Some(timer))
        else {
            return false;
        };
        let symbol = symbol.clone();
        let fresh = burst.census == Some(timer);
        if fresh {
            burst.census = None;
        } else {
            burst.confirm = None;
        }
        let mut ids = if burst.census.is_none() && burst.confirm.is_none() {
            self.account
                .amend_census
                .remove(&symbol)
                .map_or_else(Vec::new, |burst| burst.ids)
        } else {
            burst.ids.clone()
        };
        // A fill, cancel or close already ended it: no price is left to prove.
        ids.retain(|id| !Self::amend_ended(cx, id));
        if ids.is_empty() {
            return true;
        }
        if self
            .account
            .reconcile
            .get(&symbol)
            .is_some_and(|entry| entry.abandoned)
        {
            // Its open orders can't be read, so no census can settle these: the burst
            // ends with this one report, and a later ack starts a new one.
            if let Some(burst) = self.account.amend_census.remove(&symbol) {
                for timer in [burst.census, burst.confirm].into_iter().flatten() {
                    cx.clear_timer(timer);
                }
            }
            Self::amend_unconfirmed(cx, &symbol, ids.into_iter());
            return true;
        }
        let entry = self
            .account
            .reconcile
            .entry(symbol.clone())
            .or_insert_with(|| Reconcile {
                amend_only: true,
                ..Reconcile::default()
            });
        if fresh {
            entry.amend_unproven = 0;
        }
        entry.generation += 1;
        let generation = entry.generation;
        for id in ids {
            match entry.amended.iter_mut().find(|(owed, _)| *owed == id) {
                Some((_, owed)) => *owed = generation,
                None => entry.amended.push((id, generation)),
            }
        }
        self.orders_reconcile(cx);
        true
    }
    /// A census the stream outran settles nothing: its orders are asked again once,
    /// unless a newer read already owes them.
    fn amend_census_outran(&mut self, cx: &Cx<'_, Pending>, read: &OrdersRead) {
        let Some(entry) = self.account.reconcile.get_mut(&read.symbol) else {
            return;
        };
        entry.amended.retain(|(id, _)| !Self::amend_ended(cx, id));
        let owed = entry
            .amended
            .iter()
            .any(|(id, generation)| *generation == read.generation && read.amended.contains(id));
        if owed && entry.generation == read.generation && !entry.amend_reasked {
            entry.amend_reasked = true;
            entry.generation += 1;
            let generation = entry.generation;
            for (id, owed) in &mut entry.amended {
                if read.amended.contains(id) {
                    *owed = generation;
                }
            }
        }
    }
    /// A census that went out after the acks moves each amended open row to its
    /// listed price. An unlisted one stays: absence here proves nothing (TEAL-212).
    /// A read that skipped rows still owes the ones it did not list, and a listed
    /// price a pending cancel or update kept off its row stays owed, unless the order
    /// has since ended. A listed row older than the order's last frame moves nothing:
    /// that frame, as on the frame path, already proved the price. A versioned row moves
    /// its fill quantities with its price, since its version then fences older frames.
    /// Writing a row proves nothing, and neither does an omission: an amend settles only
    /// once its stored row shows the accepted price, so a lagging or omitting census
    /// leaves it owed to the capped re-reads.
    fn apply_amend_census(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: &OrdersRead,
        listed: &HashMap<String, (Order, u64)>,
    ) {
        for id in &read.amended {
            if let Some((row, version)) = listed.get(id) {
                if *version > 0
                    && self
                        .account
                        .order_versions
                        .get(id)
                        .is_some_and(|last| version < last)
                {
                    continue;
                }
                let mut moved = false;
                cx.store.update_order(id, |order| {
                    if order.status == OrderStatus::Open {
                        order.price = row.price;
                        if *version > 0 {
                            order.amount = row.amount;
                            order.filled = row.filled;
                            order.remaining = row.remaining;
                            order.last_update = row.last_update;
                        }
                        moved = true;
                    }
                });
                // The moved row now holds this version, so an older frame fails the frame
                // path's version check instead of putting its price back. As for any
                // write, a snapshot already pending only merges: its rows may predate this.
                if moved {
                    if *version > 0 {
                        self.account.order_versions.insert(id.clone(), *version);
                    }
                    self.account.order_revision += 1;
                }
            }
        }
        let shown: HashSet<&str> = (read.amended.iter())
            .filter(|id| self.amend_shown(cx, id))
            .map(String::as_str)
            .collect();
        if let Some(entry) = self.account.reconcile.get_mut(&read.symbol) {
            entry.amend_reasked = false;
            entry.amended.retain(|(id, owed)| {
                !Self::amend_ended(cx, id)
                    && (*owed > read.generation
                        || !read.amended.contains(id)
                        || !shown.contains(id.as_str()))
            });
        }
        // A shown price settles its amend, so the confirming census owes it no longer;
        // a fresh census still pending means an ack since this read, whose price is owed.
        if (self.account.amend_census.get(&read.symbol)).is_some_and(|burst| burst.census.is_some())
        {
            return;
        }
        let settled: Vec<String> = (shown.into_iter())
            .filter(|id| {
                self.account.amend_accepted.contains_key(*id)
                    && !Self::amend_ended(cx, id)
                    && !self.amend_owed_by_read(&read.symbol, id)
            })
            .map(str::to_owned)
            .collect();
        for id in settled {
            if let Some(accepted) = self.account.amend_accepted.remove(&id) {
                cx.clear_timer(accepted.deadline);
            }
            if let Some(burst) = self.account.amend_census.get_mut(&read.symbol) {
                burst.ids.retain(|owed| *owed != id);
                if burst.ids.is_empty()
                    && let Some(burst) = self.account.amend_census.remove(&read.symbol)
                {
                    for timer in [burst.census, burst.confirm].into_iter().flatten() {
                        cx.clear_timer(timer);
                    }
                }
            }
        }
    }
    fn amend_owed_by_read(&self, symbol: &str, id: &str) -> bool {
        (self.account.reconcile.get(symbol))
            .is_some_and(|entry| entry.amended.iter().any(|(owed, _)| owed == id))
    }
    /// Whether the stored row shows the amend's accepted price. A retired amend owes none.
    fn amend_shown(&self, cx: &Cx<'_, Pending>, id: &str) -> bool {
        self.account.amend_accepted.get(id).is_none_or(|accepted| {
            cx.store
                .order(id)
                .is_some_and(|order| order.price == accepted.price)
        })
    }
    /// Whether an amended order has ended (gone, Closed or Canceled), leaving no price
    /// to prove. A Canceling or Updating row has not: a refused cancel reopens it.
    fn amend_ended(cx: &Cx<'_, Pending>, id: &str) -> bool {
        cx.store
            .order(id)
            .is_none_or(|order| matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled))
    }
    /// Amended orders no census can read back: their shown price may be stale
    /// until a private frame reports them (TEAL-226).
    fn amend_unconfirmed(
        cx: &mut Cx<'_, Pending>,
        symbol: &str,
        ids: impl Iterator<Item = String>,
    ) {
        for id in ids {
            cx.notice(
                Level::Warn,
                code::CHILD_LEG_FAILED,
                format!(
                    "Phemex {symbol} order {id} was amended, but its open orders can't be read \
                     back; its shown price may be stale until Phemex reports it"
                ),
            );
        }
    }
    pub(crate) fn orders_read_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: OrdersRead,
        error: &str,
    ) {
        if let Some(entry) = self.account.reconcile.get_mut(&read.symbol) {
            entry.reading = false;
            entry.failures = entry.failures.saturating_add(1);
            let wait = cx.jittered(Backoff::new(1_000.0, 5, f64::INFINITY).delay(entry.failures));
            entry.not_before = entry.not_before.max(cx.now + wait);
        }
        // Keep the cause, never the response body.
        let cause = error.split_once(": ").map_or(error, |(cause, _)| cause);
        cx.notice(
            Level::Warn,
            code::REQUEST_FAILED,
            format!(
                "Phemex {} open-order reconciliation failed: {cause}; retrying",
                read.symbol
            ),
        );
        self.orders_reconcile(cx);
    }
    fn account_fill(&mut self, cx: &mut Cx<'_, Pending>, row: &OrderRow<'_>, version: u64) {
        let id = row.execution_id.as_ref();
        if id.is_empty()
            || id == "00000000-0000-0000-0000-000000000000"
            || self.account.fills.contains(id)
            || row.exec_qty <= 0.
            || row.exec_price_rp <= 0.
            || version <= self.account.fill_floor && self.account.fill_floor > 0
        {
            return;
        }
        if row.trade_type != "Trade"
            && !matches!(row.exec_status.as_ref(), "TakerFill" | "MakerFill")
        {
            return;
        }
        let Some(side) = order_side(&row.side) else {
            return;
        };
        self.account.fills.insert(id.to_string());
        self.account.fill_queue.push_back((id.to_string(), version));
        while self.account.fill_queue.len() > RETAINED_EVENTS {
            if let Some((id, version)) = self.account.fill_queue.pop_front() {
                self.account.fills.remove(&id);
                self.account.fill_floor = self.account.fill_floor.max(version);
            }
        }
        if row.cumulative().is_none() && row.leaves().is_none() {
            if self.account.uncertain_fills.len() < RETAINED_EVENTS
                || self
                    .account
                    .uncertain_fills
                    .contains_key(row.order_id.as_ref())
            {
                self.account
                    .uncertain_fills
                    .entry(row.order_id.to_string())
                    .and_modify(|(symbol, time)| {
                        *time = (*time).max(version);
                        if !symbol.eq_ignore_ascii_case(&row.symbol) {
                            self.account.uncertainty_overflow = true;
                        }
                    })
                    .or_insert_with(|| (row.symbol.to_string(), version));
            } else {
                self.account.uncertainty_overflow = true;
                cx.notice(Level::Warn, code::STREAM_UNAVAILABLE,"Phemex execution reconciliation capacity exceeded; reconnecting for an authoritative snapshot");
                if let Some(feed) = self.account.feed {
                    cx.retire_socket(feed, RetireReason::Closed);
                }
            }
        }
        cx.fill(Fill {
            id: Some(id.to_string()),
            order_id: row.order_id.to_string(),
            symbol: row.symbol.to_string(),
            side,
            price: row.exec_price_rp,
            amount: row.exec_qty,
        });
    }
    /// A finished status is final even when the order type is unreadable: the stored copy
    /// and its legs end, so a current list never keeps an order a frame reported over.
    fn end_unreadable_order(&mut self, cx: &mut Cx<'_, Pending>, row: &OrderRow<'_>, version: u64) {
        let Some(status) = row.status() else { return };
        cx.order_readable(&row.order_id);
        self.account
            .remember_terminal(row.order_id.to_string(), version);
        // A pending cancel or update has not ended the order; this row does.
        let live = |o: &Order| {
            matches!(
                o.status,
                OrderStatus::Open | OrderStatus::Canceling | OrderStatus::Updating
            )
        };
        if cx.store.order(&row.order_id).is_some_and(live) {
            cx.store.set_order_status(&row.order_id, status);
        }
        for suffix in ["__stop_loss", "__take_profit"] {
            let leg = format!("{}{suffix}", row.order_id);
            if cx.store.order(&leg).is_some_and(live) {
                cx.store.set_order_status(&leg, OrderStatus::Canceled);
            }
        }
    }
    fn arm_order_snapshot_retry(&mut self, cx: &mut Cx<'_, Pending>) {
        if cx.store.loaded().orders_stale && self.account.snapshot_retry.is_none() {
            let delay = 5_000. * f64::from(1 << self.account.snapshot_retry_attempt.min(3));
            self.account.snapshot_retry = Some(cx.set_timer(delay));
        }
    }

    fn arm_unreadable_backstop(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.unreadable_backstop.is_none() {
            self.account.unreadable_backstop = Some(cx.set_timer(UNREADABLE_BACKSTOP_MS));
        }
    }

    pub(crate) fn account_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        if self.account.unreadable_backstop == Some(timer) {
            self.account.unreadable_backstop = None;
            if self.account.unreadable_hold
                && cx.store.loaded().orders_stale
                && let Some(feed) = self.account.feed
            {
                if self.trading.settled() {
                    cx.notice(
                        Level::Warn,
                        code::STREAM_UNAVAILABLE,
                        "Phemex orders still unreadable; refreshing the private stream once",
                    );
                    cx.retire_socket(feed, RetireReason::Closed);
                } else {
                    self.arm_unreadable_backstop(cx);
                }
            }
            return true;
        }
        if self.account.snapshot_retry == Some(timer) {
            self.account.snapshot_retry = None;
            if cx.store.loaded().orders_stale
                && let Some(feed) = self.account.feed
            {
                if self.account.unreadable_hold && cx.has_unreadable_orders() {
                    // A new snapshot would list the same unreadable orders: keep this stream.
                } else if self.trading.settled() {
                    self.account.snapshot_retry_attempt =
                        self.account.snapshot_retry_attempt.saturating_add(1);
                    cx.notice(
                        Level::Warn,
                        code::STREAM_UNAVAILABLE,
                        "Phemex order snapshot incomplete; refreshing the private stream",
                    );
                    cx.retire_socket(feed, RetireReason::Closed);
                } else {
                    // A replacement may still need this stream to observe the cancel.
                    self.arm_order_snapshot_retry(cx);
                }
            }
            return true;
        }
        if let Some(at) = self
            .account
            .replace_refresh
            .iter()
            .position(|t| *t == timer)
        {
            self.account.replace_refresh.swap_remove(at);
            self.account_refresh(cx);
            return true;
        }
        if self.account.reconcile_timer == Some(timer) {
            self.account.reconcile_timer = None;
            self.orders_reconcile(cx);
            return true;
        }
        if self.amend_census_due(cx, timer) || self.amend_deadline(cx, timer) {
            self.wake_moved_stops(cx, None);
            return true;
        }
        if self.account.refresh == Some(timer) {
            self.account.refresh = None;
            self.account_cycle(cx);
            return true;
        }
        if self.account.resting_timer == Some(timer) {
            self.read_resting_rows(cx);
            return true;
        }
        if self.account.deadline == Some(timer) {
            self.account.deadline = None;
            for context in &mut self.account.reads {
                if let Some(context) = context.take() {
                    let _ = cx.finish_http_context(&context);
                }
            }
            let lost = safe_cex_engine::VenueError::new(
                "Phemex positions read exceeded its 20-second deadline",
            )
            .kind(safe_cex_engine::ErrorKind::Timeout);
            for key in 0..CURRENCIES.len() as u8 {
                let read = self.account.cycle as u32;
                self.account.fresh_positions.failed(cx, key, read, &lost);
            }
            for currency in 0..CURRENCIES.len() {
                if self.account.pending & (1 << currency) != 0 {
                    self.account_missed(cx, currency);
                }
            }
            self.account.cycle += 1;
            self.account.pending = 0;
            self.account.failures = self.account.failures.saturating_add(1);
            cx.notice(
                Level::Warn,
                code::REQUEST_FAILED,
                "Phemex private reconciliation exceeded 20-second deadline; retaining state",
            );
            self.account.refresh = Some(cx.set_poll_timer_with_bounds(
                2_000.,
                safe_cex_engine::PollTimerBounds {
                    not_before_ms: self.paused_until.max(cx.now + 2_000.),
                    ..Default::default()
                },
            ));
            self.read_fresh_positions_again(cx);
            return true;
        }
        false
    }
}
impl State {
    fn install_context(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: &str,
        context: Context,
        authoritative: bool,
    ) {
        if authoritative {
            self.confirmed_modes.remove(symbol);
        }
        self.contexts.insert(symbol.to_string(), context);
        let leverage = if context.long_leverage > 0. {
            context.long_leverage
        } else {
            context.short_leverage
        };
        if leverage > 0. {
            cx.store.update_setting(symbol, |s| {
                s.leverage = leverage;
                s.buy_leverage = (context.long_leverage > 0.).then_some(context.long_leverage);
                s.sell_leverage = (context.short_leverage > 0.).then_some(context.short_leverage);
                s.margin_type = Some(context.margin_type)
            });
        }
        cx.store.set_hedged(self.any_hedged());
    }
}
fn holds_position(cx: &Cx<'_, Pending>, currency: usize) -> bool {
    cx.store.positions().iter().any(|p| {
        cx.store
            .market(&p.symbol)
            .is_some_and(|m| m.quote == CURRENCIES[currency])
    })
}
fn currency_upnl(cx: &Cx<'_, Pending>, currency: usize) -> f64 {
    let upnl: f64 = cx
        .store
        .positions()
        .iter()
        .filter(|p| {
            cx.store
                .market(&p.symbol)
                .is_some_and(|m| m.quote == CURRENCIES[currency])
        })
        .map(|p| p.unrealized_pnl)
        .sum();
    (upnl * 100.).round() / 100.
}

fn position_key(row: &PositionRow<'_>, context: Context) -> String {
    let symbol = row.symbol.to_ascii_uppercase();
    if context.mode == PositionMode::Oneway {
        symbol
    } else {
        format!(
            "{symbol}:{}",
            if row.pos_side == "Long" || row.side == "Buy" {
                "long"
            } else {
                "short"
            }
        )
    }
}

fn order_row_version(row: &OrderRow<'_>, timestamp: u64) -> u64 {
    let version = row.version();
    if version > 0 { version } else { timestamp }
}

#[derive(Clone, Copy)]
struct ReplacementEvidence {
    marker: u64,
    observed: u64,
}

impl ReplacementEvidence {
    fn resolved_by(self, row: &OrderRow<'_>) -> bool {
        let version = row.version();
        let readded = row.exec_status == "ReAdded" && row.status() == Some(OrderStatus::Open);
        !row.unrecognized()
            && !row.replaced_out()
            && version > 0
            && version >= self.observed
            && (self.marker > 0 && version > self.marker || readded)
    }
}

fn note_replacement_marker(
    row: &OrderRow<'_>,
    replacements: &mut HashMap<String, ReplacementEvidence>,
) {
    let version = row.version();
    let evidence = replacements
        .entry(row.order_id.to_string())
        .or_insert(ReplacementEvidence {
            marker: version,
            observed: version,
        });
    evidence.observed = evidence.observed.max(version);
    evidence.marker = if evidence.marker == 0 || version == 0 {
        0
    } else {
        evidence.marker.max(version)
    };
}

#[derive(Default)]
struct ReplacementRows {
    skipped: HashSet<usize>,
    unresolved: bool,
}

/// A packet timestamp cannot order replacement rows. Select their evidence before applying any of it.
fn select_replacement_rows(
    rows: &[OrderRow<'_>],
    known_versions: &HashMap<String, u64>,
    replacements: &mut HashMap<String, ReplacementEvidence>,
    snapshot: bool,
    now: f64,
) -> ReplacementRows {
    let mut selection = ReplacementRows::default();
    // A refused replace changed nothing, so no successor row follows it.
    (selection.skipped).extend((0..rows.len()).filter(|&index| rows[index].replace_refused()));
    for (index, row) in rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.replaced_out())
    {
        let version = row.version();
        if snapshot
            || version == 0
            || known_versions
                .get(row.order_id.as_ref())
                .is_none_or(|&known| version >= known)
        {
            note_replacement_marker(row, replacements);
        } else {
            selection.skipped.insert(index);
        }
    }
    if replacements.is_empty() {
        return selection;
    }
    let mut groups = HashMap::<&str, Vec<usize>>::new();
    for (index, row) in rows.iter().enumerate() {
        if !row.replace_refused() && replacements.contains_key(row.order_id.as_ref()) {
            groups.entry(row.order_id.as_ref()).or_default().push(index);
        }
    }
    for (id, group) in groups {
        let evidence = replacements.get_mut(id).expect("grouped replacement");
        let mut untimed = false;
        for &index in &group {
            selection.skipped.insert(index);
            let version = rows[index].version();
            evidence.observed = evidence.observed.max(version);
            untimed |= version == 0;
        }
        let known = known_versions.get(id).copied().unwrap_or_default();
        let mut newest = group.into_iter().filter(|&index| {
            let row = &rows[index];
            !row.replaced_out() && row.version() == evidence.observed
        });
        if let Some(index) = newest.next()
            && !untimed
            && evidence.observed >= known
            && newest.next().is_none()
            && evidence.resolved_by(&rows[index])
            && rows[index].orders(now).is_some()
        {
            selection.skipped.remove(&index);
        } else {
            selection.unresolved = true;
        }
    }
    selection
}

/// A row older than the order's known native version, which cannot end it.
fn superseded_row(row: &OrderRow<'_>, order_versions: &HashMap<String, u64>) -> bool {
    row.version() > 0
        && order_versions
            .get(row.order_id.as_ref())
            .is_some_and(|last| row.version() < *last)
}

/// Whether an unreadable finished row may end its order. A snapshot needs version evidence
/// that covers the known order; the live stream also trusts a versionless row.
fn unreadable_end_admitted(
    row: &OrderRow<'_>,
    order_versions: &HashMap<String, u64>,
    snapshot: bool,
) -> bool {
    match order_versions.get(row.order_id.as_ref()) {
        Some(&known) if snapshot => row.version() >= known,
        _ => !superseded_row(row, order_versions),
    }
}

/// Ends the kept lost copy of each order, and its legs, that `rows` report finished.
/// An unreadable row older than the order's native version keeps it, as it keeps a live order.
fn forget_finished(
    cx: &mut Cx<'_, Pending>,
    rows: &[OrderRow<'_>],
    account: &State,
    replacement_rows: &ReplacementRows,
    snapshot: bool,
) {
    let finished: Vec<String> = rows
        .iter()
        .enumerate()
        .filter(|(index, row)| {
            !replacement_rows.skipped.contains(index)
                && row.terminal()
                && (!row.unrecognized()
                    || unreadable_end_admitted(row, &account.order_versions, snapshot))
                && !account
                    .order_replacements
                    .contains_key(row.order_id.as_ref())
        })
        .flat_map(|(_, row)| {
            let id = row.order_id.to_string();
            [format!("{id}__stop_loss"), format!("{id}__take_profit"), id]
        })
        .collect();
    if !finished.is_empty() {
        let ids: Vec<&str> = finished.iter().map(String::as_str).collect();
        cx.store.forget_lost_orders(&ids);
    }
}
