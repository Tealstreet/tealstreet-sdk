//! Account snapshots fence newer writes; position WS IDs do not replace REST financial state.
use crate::history::TRADES;
use crate::sign::{self, Params};
use crate::wire::*;
use crate::{BitunixFutures, Feed, Pending, REST};
use safe_cex_engine::ControlFrame;
use safe_cex_engine::Level;
use safe_cex_engine::coverage::{RowAdmission, row_skipped};
use safe_cex_engine::credential_selection::{CredentialRole, PrimaryReason};
use safe_cex_engine::history::BackgroundCoverage;
use safe_cex_engine::log::code;
use safe_cex_engine::model::*;
use safe_cex_engine::num;
use safe_cex_engine::request_context::plan::{CallAuth, CallTerms, RetryWindow, SerialCall, Slot};
use safe_cex_engine::request_context::{
    Context, Operation, Plan, Policy, Preflight, RetryPolicy, Scope,
};
use safe_cex_engine::selected_read::{
    AdmittedRead, ReadPolicy, ReadRequest, ReadRole, SelectedRead,
};
use safe_cex_engine::store::MarketSetting;
use safe_cex_engine::{Cx, ErrorKind, Fill, Method, Response, TimerId, VenueError};
use std::collections::{HashMap, HashSet};

pub const ACCOUNT: &str = "/api/v1/futures/account";
pub const POSITIONS: &str = "/api/v1/futures/position/get_pending_positions";
pub const SYMBOL_SETTINGS: &str = "/api/v1/futures/account/get_leverage_margin_mode";
pub const ORDERS: &str = "/api/v1/futures/trade/get_pending_orders";
pub const TPSL: &str = "/api/v1/futures/tpsl/get_pending_orders";
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Axis {
    Balance,
    Positions,
    Orders,
    Tpsl,
}
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SymbolSettings {
    leverage: f64,
    margin_mode: String,
}
fn decode_symbol_settings(response: &Response<'_>) -> Option<SymbolSettings> {
    if !crate::recovery::success(response) {
        return None;
    }
    data(response.body)
        .ok()
        .and_then(|body| serde_json::from_str::<SymbolSettings>(body).ok())
        .filter(|settings| settings.leverage.is_finite() && settings.leverage > 0.0)
}
fn answer_settings(cx: &mut Cx<'_, Pending>, symbol: &str, context: &Context) {
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Leverage {
        buy_leverage: f64,
        sell_leverage: f64,
        margin_type: MarginType,
    }
    let answer = cx.store.setting(symbol).and_then(|s| {
        let margin_type = s.margin_type?;
        serde_json::to_string(&Leverage {
            buy_leverage: s.leverage,
            sell_leverage: s.leverage,
            margin_type,
        })
        .ok()
    });
    let _ = match answer {
        Some(answer) => cx.done_context(context, answer),
        None => {
            let text = "Bitunix leverage could not be read";
            cx.fail_context(context, crate::error::not_sent(text, ErrorKind::Network))
        }
    };
}
pub struct PositionAdmission {
    id: String,
    symbol: String,
    route: String,
    mode: PositionMode,
}
/// Every size the position has had, from flat on; empty when the list is not all its fills.
/// `None` when it cannot be read.
fn position_sizes(body: &str) -> Option<Vec<f64>> {
    let (total, mut fills) = crate::trading::history_rows(body)?;
    if total != fills.len() as f64 {
        return Some(vec![]);
    }
    let mut sizes = vec![0.0];
    let (mut held, mut opening) = (0.0, None);
    // Newest first, unless the times say otherwise.
    if let [first, .., last] = fills.as_slice()
        && time_ms(&first.ctime) >= time_ms(&last.ctime)
    {
        fills.reverse();
    }
    for fill in &fills {
        let side = order_side(&fill.side);
        held += if side == *opening.get_or_insert(side) {
            fill.qty.0
        } else {
            -fill.qty.0
        };
        sizes.push(held.abs());
    }
    Some(sizes)
}
/// A position holds only one position TP/SL. Of several unproven orders on one position,
/// list the largest whole and the rest at their size, all still unproven. The list is newest
/// first and IDs carry no time, so of equal sizes the last listed, the older, is the whole one.
fn list_one_whole(native: &mut [(String, NativeOrder)], orders: &mut [Order]) {
    for index in 0..native.len() {
        let (id, n) = &native[index];
        let rivalled = native.iter().enumerate().any(|(at, (_, other))| {
            n.shares_position(other)
                && (other.untyped_size > n.untyped_size
                    || other.untyped_size == n.untyped_size && at > index)
        });
        if rivalled {
            for row in orders.iter_mut().filter(|row| row.id == *id) {
                n.list_sized(row);
            }
            native[index].1.full_position = false;
        }
    }
}
fn same_size(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-9 * a.abs().max(b.abs())
}
/// The engine authority a released account read answers under.
pub enum ReadCustody {
    /// A Background read on the read key (else Primary).
    Background(AdmittedRead),
    /// A placement's prerequisite read before its Plan exists (Primary).
    Preflight(Preflight, Context),
    /// A prerequisite read as the job's own serial Read call (Primary).
    Plan(Plan, Slot, Context),
}
impl ReadCustody {
    pub(crate) fn context(&self) -> &Context {
        match self {
            Self::Background(read) => read.context(),
            Self::Preflight(_, context) | Self::Plan(_, _, context) => context,
        }
    }
    pub(crate) fn delivered(&self, cx: &Cx<'_, Pending>) -> bool {
        match self {
            Self::Background(read) => cx.validate_http_context(read.context()).is_ok(),
            Self::Preflight(preflight, context) => {
                cx.validate_preflight_delivery(preflight, context).is_ok()
            }
            Self::Plan(plan, _, context) => cx.validate_plan_delivery(plan, context).is_ok(),
        }
    }
}
pub struct Read {
    pub custody: Option<ReadCustody>,
    pub axis: Axis,
    pub generation: u64,
    pub balance_write_revision: u64,
    pub position_write_revision: u64,
    pub order_token: Option<safe_cex_engine::OrderSnapshotToken>,
    pub serial: u64,
    pub after: Option<u32>,
    pub positions: Vec<Position>,
    pub position_rejected: RowAdmission<String>,
    pub position_admitted: Vec<PositionAdmission>,
    pub identities: Vec<(String, String)>,
    pub orders: Vec<Order>,
    pub order_rejected: RowAdmission<String>,
    pub order_accepted: HashSet<String>,
    pub order_newer: RowAdmission<String>,
    pub native: Vec<(String, NativeOrder)>,
    pub invalid: bool,
    /// Filled quantity by order.
    pub baselines: Vec<(String, f64)>,
    /// A Primary order snapshot after an uncertain write.
    pub reconcile: bool,
    /// `order_read_epoch` at dispatch: a release clears only marks it saw.
    pub epoch: u64,
    /// When it was asked for.
    pub issued: f64,
}
impl Read {
    pub(crate) fn orders_current(&self, store: &safe_cex_engine::Store) -> bool {
        self.order_token
            .as_ref()
            .is_some_and(|token| store.orders_snapshot_current(token))
    }

    pub(crate) fn partial_orders(&self) -> bool {
        self.order_rejected.any() || self.order_newer.overflowed()
    }
    fn reject_order(&mut self, cx: &mut Cx<'_, Pending>, item: &str) {
        let symbol = order_row_symbol(cx.store, item);
        self.order_rejected.skip_in(
            cx,
            order_identity(item),
            &symbol,
            Level::Warn,
            "Bitunix malformed order row; keeping its cached native family",
        );
    }
}
fn order_row_symbol(store: &safe_cex_engine::Store, item: &str) -> String {
    #[derive(serde::Deserialize)]
    struct Row<'a> {
        #[serde(borrow)]
        symbol: &'a str,
    }
    let row = serde_json::from_str::<Row<'_>>(item).ok();
    safe_cex_engine::coverage::fence_symbol(store, row.as_ref().map(|row| row.symbol))
}

fn order_identity(item: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Identity<'a> {
        #[serde(
            borrow,
            default,
            deserialize_with = "text",
            alias = "id",
            rename = "orderId"
        )]
        raw: Str<'a>,
    }
    serde_json::from_str::<Identity<'_>>(item)
        .ok()
        .filter(|row| !row.raw.is_empty())
        .map(|row| row.raw.into_owned())
}
impl Read {
    fn reject_position(&mut self, cx: &mut Cx<'_, Pending>, item: &str) {
        cx.store.invalidate_positions();
        #[derive(serde::Deserialize)]
        struct Identity<'a> {
            #[serde(
                borrow,
                default,
                alias = "instId",
                alias = "contract",
                alias = "instrument"
            )]
            symbol: Str<'a>,
        }
        let key = serde_json::from_str::<Identity<'_>>(item)
            .ok()
            .filter(|v| !v.symbol.is_empty())
            .map(|v| v.symbol.into_owned());
        let missing = key
            .clone()
            .filter(|symbol| cx.store.market(symbol).is_none())
            .unwrap_or_default();
        self.position_rejected.skip_in(
            cx,
            key,
            &missing,
            Level::Warn,
            "Bitunix malformed position row; keeping its cached scope",
        );
    }
}
#[derive(Clone, Default)]
pub struct NativeOrder {
    pub raw_id: String,
    pub position_id: String,
    pub full_position: bool,
    /// Both legs listed at this one size and no type: a position TP/SL, or a sized one an edit
    /// gave a second leg. Listed whole until something proves it sized (TEAL-972).
    pub untyped_size: Option<f64>,
    pub attached: bool,
    pub tp: Option<f64>,
    pub sl: Option<f64>,
    pub tp_stop: Option<StopTriggerType>,
    pub sl_stop: Option<StopTriggerType>,
    pub tp_execution: String,
    pub sl_execution: String,
    pub tp_limit: f64,
    pub sl_limit: f64,
    /// Reduce-only came from the venue's row or this session's own placement, not a default.
    pub reduce_reconciled: bool,
    /// Only a private message built this entry, and it leaves out the stop loss price
    /// (TEAL-1559): `tp` and `sl` are then not known, which is not the same as none.
    pub legs_unread: Option<LegHints>,
}
/// How long after a change of an entry's legs Bitunix's lists may still show the old ones. Live
/// 2027-01-01 they had every change within 150 ms of its answer.
pub(crate) const LEGS_SETTLE_MS: f64 = 400.0;
const LEGS_KEPT_MS: f64 = 5.0 * 60_000.0;
/// The legs such a message names without their price, so a list without them proves nothing.
#[derive(Clone, Copy, Debug, Default)]
pub struct LegHints {
    pub tp: bool,
    pub sl: bool,
    /// An update names a type for both as soon as the order has one of them, so only one need show.
    pub either: bool,
    /// Only a fill's message raised the doubt. An edit reads first; the filled part's stop, which must
    /// not wait, goes by the legs as known.
    pub fill: bool,
}
/// The legs an entry of this session was sent with.
#[derive(Clone, Default)]
pub struct PlacedLegs {
    pub tp: Option<f64>,
    pub sl: Option<f64>,
    pub tp_stop: Option<StopTriggerType>,
    pub sl_stop: Option<StopTriggerType>,
}
impl NativeOrder {
    /// Whether `other` is another order, unproven like this one, on the same position.
    fn shares_position(&self, other: &Self) -> bool {
        self.untyped_size.is_some()
            && other.untyped_size.is_some()
            && !self.position_id.is_empty()
            && other.position_id == self.position_id
            && other.raw_id != self.raw_id
    }
    /// The list's own size, as any sized TP/SL row carries it.
    fn list_sized(&self, row: &mut Order) {
        if let Some(size) = self.untyped_size {
            row.amount = size;
            row.remaining = size;
        }
    }
}
pub struct OrderReadProgress {
    serial: u64,
    issued: f64,
    timer: TimerId,
    dirty: bool,
    /// Issued as an owed uncertain-write census: a re-ask joins it.
    owed: bool,
    newer: RowAdmission<String>,
    rejected: RowAdmission<String>,
}
#[derive(Default)]
pub struct AccountState {
    /// A startup read already met one 10007; legacy re-signs once, so the next is final.
    pub signature_retried: bool,
    pub(crate) recovery: crate::recovery::State,
    /// Set while an uncertain write's census is issued: it supersedes an
    /// ordinary census in flight and joins an owed one.
    pub reconcile: bool,
    /// Regular and TP/SL census owed to an uncertain write: the first serial
    /// issued after the request. Reads stay Primary-signed until a complete
    /// snapshot at or past it commits.
    pub owed: [Option<u64>; 2],
    /// Set while the engine re-asks (`cx.reconcile_reask`) with a debt still
    /// owed: an owed census in flight is joined at its floor.
    pub reask: bool,
    /// The dispatch epoch of each slot's paying snapshot since the last new
    /// request; the release needs both and reports from the earlier.
    pub paid: [Option<u64>; 2],
    /// Markets of rows those paid censuses rejected, which stay fenced.
    pub paid_unproven: Vec<String>,
    /// Symbols whose leverage/margin mode were read on first candle interest or when asked for.
    pub symbol_settings: std::collections::HashSet<String>,
    /// `FetchLeverage` commands waiting for that read.
    settings_asks: Vec<(String, Context)>,
    /// Symbols whose read has ended since, so their commands can be answered.
    settings_ended: HashSet<String>,
    /// Serial of the last balance read that was answered (reply or failure).
    pub balance_answered: u64,
    /// When any issuer last dispatched a balance read.
    pub balance_polled_at: f64,
    pub generations: [u64; 3],
    pub balance_write_revision: u64,
    pub position_write_revision: u64,
    /// Current ordinary or command-owned read; background refresh cannot supersede it.
    pub position_read: Option<(u64, f64)>,
    pub position_dirty: bool,
    pub(crate) fresh_positions: safe_cex_engine::fresh_positions::FreshPositions,
    /// The typed cause of the read failure being delivered, for its waiters.
    pub(crate) read_error: Option<safe_cex_engine::VenueError>,
    pub serials: [u64; 4],
    pub initial_orders: [Option<Read>; 2],
    pub order_reads: [Option<OrderReadProgress>; 2],
    pub terminal: HashMap<String, f64>,
    pub timers: [Option<TimerId>; 3],
    pub tick: Option<TimerId>,
    pub count: u32,
    pub position_ids: HashMap<String, String>,
    pub ws_position_ids: HashMap<String, String>,
    /// The last positions read answered with every row readable, by its serial.
    positions_answered: u64,
    /// Position ids a listed TP/SL named that no position has yet, with the last positions read
    /// asked before that. A later one decides (TEAL-1509).
    unplaced_positions: HashMap<String, u64>,
    pub native: HashMap<String, NativeOrder>,
    lost_protection_ids: HashMap<String, String>,
    /// Raw ids known to be a position TP/SL: the REST pending list carries no `type` (AGT-71).
    pub full_position_ids: HashSet<String>,
    /// Raw ids known to be a sized TP/SL, by a typed push or by the position's fills (TEAL-972).
    pub sized_ids: HashSet<String>,
    /// When the fills last lacked an untyped order's size, by raw id. They may have been behind the
    /// list then, so only a read after a newer list proves it sized. `INFINITY`: they had it.
    sizes_checked: HashMap<String, f64>,
    /// When the last complete TP/SL list was applied.
    tpsl_listed: f64,
    /// When the last whole list of each, orders and stops, was asked for.
    #[cfg(not(target_arch = "wasm32"))]
    lists_asked: [Option<f64>; 2],
    /// When the fills read still out was sent; one lost without an answer stops counting.
    fills_read: Option<f64>,
    pub tifs: HashMap<String, TimeInForce>,
    pub reduces: HashMap<String, bool>,
    pub legs: HashMap<String, PlacedLegs>,
    /// When an entry's legs last changed, by raw ID: a message about it, or an accepted edit of ours.
    pub legs_changed: HashMap<String, f64>,
    /// A list asked for too soon after such a change was applied, so another one is due.
    legs_behind: bool,
    /// The venue's clock and the engine's when this account started.
    started: (f64, f64),
    pub filled: HashMap<String, f64>,
    pub pending_executions: HashMap<String, f64>,
    pub login_answered: bool,
    /// The private socket's login succeeded since it last opened.
    pub private_live: bool,
    /// A private event moved margin: the next tick reads balance even when slowed.
    pub balance_due: bool,
}
impl AccountState {
    pub(crate) fn note_legs_changed(&mut self, raw: &str, now: f64) {
        // A stamp outlives every read that was under way when it was made.
        self.legs_changed.retain(|_, at| now - *at < LEGS_KEPT_MS);
        self.legs_changed.insert(raw.to_owned(), now);
    }
    /// The account's order list is as old as the older of its two halves.
    #[cfg(not(target_arch = "wasm32"))]
    fn list_landed(&mut self, store: &mut safe_cex_engine::Store, slot: usize, asked: f64) {
        self.lists_asked[slot] = Some(asked);
        if let [Some(orders), Some(stops)] = self.lists_asked {
            store.set_account_orders_listed_at(orders.min(stops));
        }
    }

    /// Whether a list asked for at `asked` shows the legs as they last changed.
    pub(crate) fn legs_settled(&self, raw: &str, asked: f64) -> bool {
        self.legs_changed
            .get(raw)
            .is_none_or(|at| asked >= at + LEGS_SETTLE_MS)
    }
    pub(crate) fn native_order_id<'a>(&'a self, id: &'a str, tpsl: bool) -> &'a str {
        self.native
            .get(id)
            .map(|meta| meta.raw_id.as_str())
            .or_else(|| {
                if tpsl {
                    self.lost_protection_ids.get(id).map(String::as_str)
                } else {
                    None
                }
            })
            .unwrap_or(id)
    }
    /// Whether the venue says an order was created after this account started. The start
    /// is held as an age too, so a later clock correction moves it as well.
    fn created_in_session(&self, cx: &Cx<'_, Pending>, created: f64) -> bool {
        let (utc, now) = self.started;
        created > 0.0 && created >= utc.min(cx.protocol_now() - (cx.now - now))
    }
}
/// The TS Bitunix tick (exchange metadata): balance every tick, the full
/// account every 32 ticks.
const TICK_MS: f64 = 500.0;
/// With the private socket live its balance events drive reads, so the poll only
/// catches what they miss: every 5 s instead of every tick.
const LIVE_BALANCE_TICKS: u32 = 10;
/// An unanswered balance read is abandoned after this long.
const BALANCE_STALL_MS: f64 = 10_000.0;
const POSITION_STALL_MS: f64 = 10_000.0;
const ORDER_STALL_MS: f64 = 10_000.0;

impl Axis {
    fn order_slot(self) -> Option<usize> {
        match self {
            Self::Orders => Some(0),
            Self::Tpsl => Some(1),
            _ => None,
        }
    }
    pub(crate) fn index(self) -> usize {
        match self {
            Self::Balance => 0,
            Self::Positions => 1,
            Self::Orders | Self::Tpsl => 2,
        }
    }
}
pub fn order_side(s: &str) -> OrderSide {
    if s.eq_ignore_ascii_case("BUY") {
        OrderSide::Buy
    } else {
        OrderSide::Sell
    }
}
pub fn order_type(s: &str) -> OrderType {
    match s.to_ascii_uppercase().as_str() {
        "MARKET" => OrderType::Market,
        "STOP_MARKET" => OrderType::StopLoss,
        "TAKE_PROFIT_MARKET" => OrderType::TakeProfit,
        _ => OrderType::Limit,
    }
}
pub fn tif(s: &str) -> TimeInForce {
    known_tif(s).unwrap_or(TimeInForce::GoodTillCancel)
}
/// Live socket frames carry "effect":"SHORT", which names no TIF.
pub fn known_tif(s: &str) -> Option<TimeInForce> {
    match s.to_ascii_uppercase().as_str() {
        "GTC" => Some(TimeInForce::GoodTillCancel),
        "IOC" => Some(TimeInForce::ImmediateOrCancel),
        "FOK" => Some(TimeInForce::FillOrKill),
        "POST_ONLY" => Some(TimeInForce::PostOnly),
        _ => None,
    }
}
pub(crate) fn terminal_tpsl_close(row: &OrderRow<'_>) -> bool {
    row.event == "CLOSE"
        && matches!(
            row.order_status.as_ref(),
            "CANCELED" | "SYSTEM_CANCELED" | "FILLED" | "FAILED"
        )
}

pub fn trigger(s: &str) -> StopTriggerType {
    if s.to_ascii_uppercase().starts_with("LAST") {
        StopTriggerType::LastPrice
    } else {
        StopTriggerType::MarkPrice
    }
}
fn position_key(symbol: &str, side: PositionSide) -> String {
    format!(
        "{symbol}:{}",
        if side == PositionSide::Long {
            "long"
        } else {
            "short"
        }
    )
}

impl BitunixFutures {
    pub(crate) fn private_start(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.slots.has_primary() {
            cx.store.set_balance(Balance::default());
            cx.store.set_positions(vec![]);
            cx.store.set_orders(vec![]);
            return;
        }
        // Settings reset below, the mode to unknown; symbol reads must run again.
        self.account.symbol_settings.clear();
        let settings: Vec<_> = cx
            .store
            .markets()
            .iter()
            .enumerate()
            .map(|(i, _)| {
                (
                    i as u32,
                    MarketSetting {
                        leverage: 10.0,
                        margin_type: None,
                        ..MarketSetting::default()
                    },
                )
            })
            .collect();
        cx.store.set_settings(settings);
        self.account.started = (cx.protocol_now(), cx.now);
        self.connect_feed(cx, Feed::Private);
        self.read_axis(cx, Axis::Balance);
        self.read_axis(cx, Axis::Positions);
        self.read_axis(cx, Axis::Orders);
        self.account.tick = Some(cx.set_timer(TICK_MS));
    }
    /// An account or settings read: a placement's prerequisite reads run
    /// under its command, everything else is a managed Background read.
    pub(crate) fn signed_request(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        path: &str,
        params: Params,
        pending: Pending,
    ) {
        match pending {
            Pending::Private(read) if read.after.is_some() => {
                self.issue_prerequisite(cx, path, params, read)
            }
            pending => self.issue_read(cx, path, params, pending),
        }
    }
    /// An account or settings read as a managed Background read on the read
    /// key (else Primary). Native recovery owns retries: the engine sends once.
    fn issue_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        path: &str,
        params: Params,
        pending: Pending,
    ) {
        let scope = match &pending {
            Pending::Private(read) => Some(match read.axis {
                Axis::Balance => safe_cex_engine::AccountReadScope::Balance,
                Axis::Positions => safe_cex_engine::AccountReadScope::Positions,
                Axis::Orders | Axis::Tpsl => safe_cex_engine::AccountReadScope::Orders,
            }),
            Pending::GoneOrder(_) => None,
            _ => Some(safe_cex_engine::AccountReadScope::Settings),
        };
        let stream = matches!(&pending, Pending::Private(read) if read.axis != Axis::Balance)
            .then_some(crate::recovery::LIST);
        // After an uncertain write the order census signs Primary.
        let role = match &pending {
            Pending::Private(read) if read.reconcile => ReadRole::Primary {
                reason: PrimaryReason::PostUnknownOrderRead,
                scope,
            },
            _ => ReadRole::Read { scope },
        };
        let selected = SelectedRead::select(&self.slots, role);
        let policy = ReadPolicy {
            timeout_ms: 20_000,
            pacing: None,
            retry: RetryPolicy::Never,
        };
        let read = match SelectedRead::scoped(cx, selected, Scope::Background, policy) {
            Ok(read) => read,
            Err(_) => {
                return self.fail_private(
                    cx,
                    pending,
                    "Bitunix managed read lifecycle is unavailable",
                );
            }
        };
        let query = params.query();
        let url = format!(
            "{REST}{path}{}{}",
            if query.is_empty() { "" } else { "?" },
            query
        );
        let signing = params.signing();
        let testnet = self.options.testnet;
        let recipe_url = url.clone();
        let queued = read.queue(
            cx,
            ReadRequest {
                method: Method::Get,
                url,
                body: None,
                stream,
            },
            |identity| {
                Box::new(sign::dispatch::Http::new(
                    identity.clone(),
                    Method::Get,
                    recipe_url,
                    signing,
                    None,
                    testnet,
                ))
            },
            |read| pending.with_custody(ReadCustody::Background(read)),
        );
        if let Err((pending, error)) = queued {
            self.fail_private(cx, pending, &error.venue_error().message);
        }
    }
    /// A placement's prerequisite read under its command: a Preflight read
    /// before the Plan exists, else the Plan's next serial Read call. Both sign
    /// Primary. Any refusal fails the prerequisite NotSent before a write.
    fn issue_prerequisite(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        path: &str,
        params: Params,
        mut read: Read,
    ) {
        let command = read.after.expect("a prerequisite read");
        let Some((credential, identity)) = self.trade_identity() else {
            return self.prepared(cx, command, false, None);
        };
        if !self.trading.live(command) {
            return;
        }
        let custody = match self.trading.plan(command).cloned() {
            None => {
                let preflight = self.trading.preflight(command).expect("live job").clone();
                let context = cx.preflight_read_context(
                    &preflight,
                    Policy {
                        operation: Operation::Read,
                        credential: Some(credential),
                        timeout_ms: crate::trading::CALL_MS,
                        pacing: None,
                        retry: RetryPolicy::Never,
                    },
                    CallTerms {
                        wait_ms: 0,
                        timeout_ms: crate::trading::CALL_MS,
                        attempts: 1,
                        retry_window: RetryWindow::FreshAttempt,
                    },
                );
                context.map(|context| ReadCustody::Preflight(preflight, context))
            }
            Some(plan) => match self.trading.take_current(command) {
                Some((slot, current)) => cx
                    .continue_serial_plan(
                        &plan,
                        &slot,
                        &current,
                        SerialCall {
                            // Signed with the Preflight's Primary, like every job call.
                            auth: CallAuth::Preflight,
                            operation: Operation::Read,
                            timeout_ms: crate::trading::CALL_MS,
                            attempts: 1,
                            pacing: None,
                        },
                    )
                    .and_then(|slot| {
                        cx.plan_leg_context(&plan, &slot)
                            .map(|context| ReadCustody::Plan(plan, slot, context))
                    }),
                None => Err(safe_cex_engine::request_context::Error::Revoked),
            },
        };
        let Ok(custody) = custody else {
            return self.prepared(cx, command, false, None);
        };
        let query = params.query();
        let url = format!(
            "{REST}{path}{}{}",
            if query.is_empty() { "" } else { "?" },
            query
        );
        let recipe = sign::dispatch::Http::new(
            identity,
            Method::Get,
            url.clone(),
            params.signing(),
            None,
            self.options.testnet,
        );
        let context = custody.context().clone();
        let stream = read.axis != Axis::Balance;
        read.custody = Some(custody);
        match cx.request_signed_managed(
            context,
            None,
            Method::Get,
            url,
            None,
            Box::new(recipe),
            Pending::Private(read),
        ) {
            Ok(id) => {
                if stream {
                    cx.stream_response(id, crate::recovery::LIST);
                }
            }
            Err(_) => self.prepared(cx, command, false, None),
        }
    }
    pub(crate) fn read_axis(&mut self, cx: &mut Cx<'_, Pending>, axis: Axis) {
        self.read_axis_for(cx, axis, None);
    }
    pub(crate) fn read_axis_for(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        axis: Axis,
        after: Option<u32>,
    ) {
        if !self.slots.has_primary() {
            return;
        }
        if self
            .account
            .recovery
            .blocked(cx, &crate::recovery::Key::Axis(axis))
        {
            if let Some(command) = after {
                self.prepared(cx, command, false, None);
            }
            return;
        }
        let order_token = if axis.order_slot().is_some() {
            let Some(token) = cx.store.begin_orders_snapshot() else {
                self.account.initial_orders = [None, None];
                for progress in &mut self.account.order_reads {
                    if let Some(progress) = progress.take() {
                        cx.clear_timer(progress.timer);
                    }
                }
                if let Some(timer) = self.account.timers[2].take() {
                    cx.clear_timer(timer);
                }
                cx.notice(
                    Level::Error,
                    code::SNAPSHOT_DISCARDED,
                    "Bitunix order snapshot admission exhausted",
                );
                if let Some(command) = after {
                    self.prepared(cx, command, false, None);
                }
                return;
            };
            Some(token)
        } else {
            None
        };
        if axis == Axis::Balance
            && after.is_none()
            && self.account.balance_answered != self.account.serials[0]
            && cx.now < self.account.balance_polled_at + BALANCE_STALL_MS
        {
            return;
        }
        if axis == Axis::Positions {
            if after.is_none()
                && let Some((_, issued)) = self.account.position_read
                && cx.now < issued + POSITION_STALL_MS
            {
                self.account.position_dirty = true;
                if self.account.timers[1].is_none() {
                    self.account.timers[1] =
                        Some(cx.set_timer(issued + POSITION_STALL_MS - cx.now));
                }
                return;
            }
            if let Some(timer) = self.account.timers[1].take() {
                cx.clear_timer(timer);
            }
        }
        if let Some(slot) = axis.order_slot() {
            // A re-ask keeps the owed census in flight at its floor; a new
            // request owes a census issued after it.
            let fresh = self.account.reask
                && self.account.order_reads[slot]
                    .as_ref()
                    .is_some_and(|progress| progress.owed);
            if self.account.reconcile && !fresh {
                self.account.owed[slot] = Some(self.account.serials[slot + 2] + 1);
            }
            if after.is_none()
                && let Some(progress) = self.account.order_reads[slot].as_mut()
                && cx.now < progress.issued + ORDER_STALL_MS
                && (progress.owed || !self.account.reconcile)
            {
                progress.dirty = true;
                return;
            }
            if let Some(progress) = self.account.order_reads[slot].take() {
                cx.clear_timer(progress.timer);
            }
        }
        let path = match axis {
            Axis::Balance => ACCOUNT,
            Axis::Positions => POSITIONS,
            Axis::Orders => ORDERS,
            Axis::Tpsl => TPSL,
        };
        let params = if axis == Axis::Balance {
            Params::default().str("marginCoin", "USDT")
        } else if axis.order_slot().is_some() && after.is_some_and(|id| self.trading.keeps(id)) {
            // Bitunix lists only 10 rows unless asked for more.
            Params::default().str("limit", "100")
        } else {
            Params::default()
        };
        let slot = match axis {
            Axis::Balance => 0,
            Axis::Positions => 1,
            Axis::Orders => 2,
            Axis::Tpsl => 3,
        };
        self.account.serials[slot] += 1;
        if axis == Axis::Balance {
            self.account.balance_polled_at = cx.now;
        }
        let read = Read {
            custody: None,
            after,
            serial: self.account.serials[slot],
            axis,
            generation: self.account.generations[axis.index()],
            balance_write_revision: self.account.balance_write_revision,
            position_write_revision: self.account.position_write_revision,
            order_token,
            positions: vec![],
            position_rejected: Default::default(),
            position_admitted: vec![],
            identities: vec![],
            orders: vec![],
            order_rejected: Default::default(),
            order_accepted: HashSet::new(),
            order_newer: Default::default(),
            native: vec![],
            invalid: false,
            baselines: vec![],
            reconcile: axis
                .order_slot()
                .is_some_and(|slot| self.account.owed[slot].is_some()),
            epoch: cx.order_read_epoch(),
            issued: cx.now,
        };
        if let Some(slot) = axis.order_slot() {
            self.account.order_reads[slot] = Some(OrderReadProgress {
                serial: read.serial,
                issued: cx.now,
                timer: cx.set_timer(ORDER_STALL_MS),
                dirty: false,
                owed: read.reconcile,
                newer: Default::default(),
                rejected: Default::default(),
            });
        }
        if axis == Axis::Positions {
            self.account.position_read = Some((read.serial, cx.now));
            self.account.position_dirty = false;
            self.account.timers[1] = Some(cx.set_timer(POSITION_STALL_MS));
        }
        self.signed_request(cx, path, params, Pending::Private(read));
    }
    /// `readPositions`: wait on the next read. One already out may predate the
    /// close, so it is followed by a new read and never answers.
    pub(crate) fn read_positions(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.slots.has_primary() || self.account.tick.is_none() {
            let error = VenueError::new("Bitunix account is not loaded")
                .kind(safe_cex_engine::ErrorKind::InvalidInput);
            safe_cex_engine::fresh_positions::refuse(cx, error);
            return;
        }
        let need = self.account.serials[1] as u32 + 1;
        if self.account.fresh_positions.admit(cx, vec![(0, need)]) {
            self.read_axis(cx, Axis::Positions);
        }
    }

    /// A waiter this read predates gets a new one at once, not the debounce.
    fn read_fresh_positions_again(&mut self, cx: &mut Cx<'_, Pending>, serial: u32) {
        if self.account.fresh_positions.predates(0, serial) {
            self.read_axis(cx, Axis::Positions);
        }
    }

    /// A symbol's own leverage and margin mode: read once, and shared by everyone who asks meanwhile.
    pub(crate) fn fetch_leverage(&mut self, cx: &mut Cx<'_, Pending>, symbol: String) {
        let Ok(context) = cx.admit_http_command(Self::read_policy()) else {
            return;
        };
        let refusal = if !self.slots.has_primary() {
            Some("Bitunix leverage requires credentials".to_owned())
        } else if cx.store.market(&symbol).is_none() {
            Some(format!("Market {symbol} not found"))
        } else {
            None
        };
        if let Some(message) = refusal {
            let error = crate::error::not_sent(message, ErrorKind::InvalidInput);
            let _ = cx.fail_context(&context, error);
            return;
        }
        self.read_symbol_settings(cx, &symbol);
        let known = (cx.store.setting(&symbol)).is_some_and(|s| s.margin_type.is_some());
        // No read under way: one that failed is waiting for its next try.
        if known || !self.account.symbol_settings.contains(&symbol) {
            answer_settings(cx, &symbol, &context);
        } else {
            self.account.settings_asks.push((symbol, context));
        }
    }
    /// The engine lets no command finish inside another request's delivery, so this runs after it.
    pub(crate) fn finish_settings_asks(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.settings_ended.is_empty() {
            return;
        }
        let ended = std::mem::take(&mut self.account.settings_ended);
        let (asked, others): (Vec<_>, Vec<_>) = std::mem::take(&mut self.account.settings_asks)
            .into_iter()
            .partition(|(symbol, _)| ended.contains(symbol));
        self.account.settings_asks = others;
        for (symbol, context) in asked {
            answer_settings(cx, &symbol, &context);
        }
    }
    /// Like TS listenOHLCV: read a symbol's leverage and margin mode once,
    /// so a flat symbol reports its real settings instead of defaults.
    pub(crate) fn read_symbol_settings(&mut self, cx: &mut Cx<'_, Pending>, symbol: &str) {
        if !self.slots.has_primary()
            || cx.store.market(symbol).is_none()
            || self
                .account
                .recovery
                .blocked(cx, &crate::recovery::Key::Settings(symbol.into()))
            || !self.account.symbol_settings.insert(symbol.into())
        {
            return;
        }
        self.account.recovery.retain_settings(cx);
        let serial = self.account.recovery.next_settings(symbol);
        let params = Params::default()
            .str("marginCoin", "USDT")
            .str("symbol", symbol);
        let pending = Pending::SymbolSettings {
            symbol: symbol.into(),
            write_revision: self.account.position_write_revision,
            serial,
            custody: None,
        };
        self.signed_request(cx, SYMBOL_SETTINGS, params, pending);
    }
    pub(crate) fn symbol_settings_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: &str,
        write_revision: u64,
        serial: u64,
        response: Response<'_>,
    ) {
        // A newer leverage/margin acknowledgement supersedes this read.
        if !self.account.recovery.settings_current(symbol, serial) {
            return;
        }
        if write_revision != self.account.position_write_revision {
            self.account.symbol_settings.remove(symbol);
            self.account.recovery.defer(
                cx,
                crate::recovery::Key::Settings(symbol.into()),
                cx.now + 1000.0,
            );
            return;
        }
        let Some(settings) = decode_symbol_settings(&response) else {
            self.settings_failed(cx, symbol, write_revision, serial, Some(&response));
            return;
        };
        let margin = if settings.margin_mode.eq_ignore_ascii_case("ISOLATION") {
            MarginType::Isolated
        } else {
            MarginType::Cross
        };
        self.account
            .recovery
            .succeeded(cx, &crate::recovery::Key::Settings(symbol.into()));
        cx.store.update_setting(symbol, |s| {
            s.leverage = settings.leverage;
            s.margin_type = Some(margin);
        });
        cx.store.update_positions(|p| {
            if p.symbol == symbol {
                p.leverage = settings.leverage;
                p.margin_type = Some(margin);
            }
        });
        self.trading
            .settings_observed(&format!("symbol:{symbol}"), serial);
        self.account.settings_ended.insert(symbol.into());
    }
    pub(crate) fn fail_private(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: &str) {
        match pending {
            Pending::Candles { context } => {
                let _ = cx.fail_context(&context, crate::error::malformed(error, false));
            }
            Pending::Trade(request) => {
                let kind = if !self.slots.has_primary() {
                    safe_cex_engine::ErrorKind::AuthInvalid
                } else {
                    safe_cex_engine::ErrorKind::Internal
                };
                self.trade_error(cx, request, crate::error::not_sent(error, kind));
            }
            Pending::Private(read) => {
                self.account.read_error = Some(VenueError::new(error));
                self.account_failed(cx, read, None);
                self.account.read_error = None;
            }
            Pending::SymbolSettings {
                symbol,
                write_revision,
                serial,
                ..
            } => self.settings_failed(cx, &symbol, write_revision, serial, None),
            Pending::PositionFills { position_id, .. } => {
                self.position_fills_answer(cx, &position_id, None)
            }
            Pending::GoneOrder(read) => self.gone_order_settled(cx, read, None),
            Pending::FillTrades(read) => self.settle_answer(cx, read, None),
            _ => cx.retried_failure("bitunix.account:2", error),
        }
    }
    /// Login evidence the engine rejected or could not read (`sockets::control`).
    pub(crate) fn login_failed(&self, cx: &mut Cx<'_, Pending>, rejected: bool) {
        if rejected {
            cx.notice(
                Level::Error,
                code::AUTH_REJECTED,
                "Bitunix private ws login failed, double check your key and secret",
            );
        } else {
            cx.notice(
                Level::Warn,
                code::STREAM_MALFORMED,
                "Malformed Bitunix private login response",
            );
        }
    }
    pub(crate) fn login(&self, cx: &mut Cx<'_, Pending>, socket: safe_cex_engine::SocketId) {
        if let Ok((_, identity)) = self.slots.select(CredentialRole::SessionAuth) {
            cx.send_signed(
                socket,
                ControlFrame::authentication(String::new()),
                Box::new(sign::dispatch::WsLogin::new(identity.clone())),
            );
        }
    }
    pub(crate) fn position_answered(&mut self, cx: &mut Cx<'_, Pending>, read: &Read) {
        if read.axis != Axis::Positions
            || !self
                .account
                .position_read
                .is_some_and(|(serial, _)| serial == read.serial)
        {
            return;
        }
        self.account.position_read = None;
        if let Some(timer) = self.account.timers[1].take() {
            cx.clear_timer(timer);
        }
        let dirty = std::mem::take(&mut self.account.position_dirty);
        if dirty || read.generation != self.account.generations[1] {
            self.debounce(cx, Axis::Positions);
        }
    }
    /// Decorate before strict prerequisite validation and before releasing the token.
    pub(crate) fn order_overlap(&mut self, read: &mut Read) {
        if let Some(slot) = read.axis.order_slot()
            && let Some(progress) = self.account.order_reads[slot].as_mut()
            && progress.serial == read.serial
        {
            read.order_newer.extend(std::mem::take(&mut progress.newer));
            read.order_rejected
                .extend(std::mem::take(&mut progress.rejected));
        }
    }
    fn observe_order(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        tpsl: bool,
        raw: Option<String>,
        newer: bool,
    ) {
        let slot = usize::from(tpsl);
        let mut overflow = false;
        if let Some(progress) = self.account.order_reads[slot].as_mut() {
            progress.dirty = true;
            let coverage = if newer {
                &mut progress.newer
            } else {
                &mut progress.rejected
            };
            let previous = coverage.overflowed();
            coverage.reject(raw.clone());
            overflow |= !previous && coverage.overflowed();
        }
        if let Some(read) = self.account.initial_orders[slot].as_mut() {
            let coverage = if newer {
                &mut read.order_newer
            } else {
                &mut read.order_rejected
            };
            let previous = coverage.overflowed();
            coverage.reject(raw);
            overflow |= !previous && coverage.overflowed();
        }
        if overflow {
            cx.notice(Level::Warn, code::SNAPSHOT_DISCARDED, "Bitunix order overlap coverage exceeded its bound; keeping cached endpoint families");
        }
    }
    pub(crate) fn order_answered(&mut self, cx: &mut Cx<'_, Pending>, read: &Read) {
        let Some(slot) = read.axis.order_slot() else {
            return;
        };
        if !self.account.order_reads[slot]
            .as_ref()
            .is_some_and(|p| p.serial == read.serial)
        {
            return;
        }
        let progress = self.account.order_reads[slot].take().unwrap();
        cx.clear_timer(progress.timer);
        if progress.dirty || read.generation != self.account.generations[2] {
            self.debounce(cx, Axis::Orders);
        }
    }
    pub(crate) fn debounce(&mut self, cx: &mut Cx<'_, Pending>, axis: Axis) {
        let i = axis.index();
        if self.account.timers[i].is_some() {
            return;
        }
        if let Some(t) = self.account.timers[i].take() {
            cx.clear_timer(t);
        }
        self.account.timers[i] = Some(cx.set_timer(1000.0));
    }
    pub(crate) fn account_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        if let Some(keys) = self.account.recovery.timer(cx, timer) {
            for key in keys {
                match key {
                    crate::recovery::Key::Axis(axis) => self.read_axis(cx, axis),
                    crate::recovery::Key::Settings(symbol) => {
                        self.read_symbol_settings(cx, &symbol)
                    }
                    crate::recovery::Key::Fills => self.read_untyped_fills(cx),
                }
            }
            return true;
        }
        if let Some(slot) = self
            .account
            .order_reads
            .iter()
            .position(|p| p.as_ref().is_some_and(|p| p.timer == timer))
        {
            let progress = self.account.order_reads[slot].as_mut().unwrap();
            let remaining = progress.issued + ORDER_STALL_MS - cx.now;
            if remaining > 0.0 {
                progress.timer = cx.set_timer(remaining);
            } else {
                self.read_axis(cx, if slot == 0 { Axis::Orders } else { Axis::Tpsl });
            }
            return true;
        }
        if self.account.tick == Some(timer) {
            self.restore_retired(cx);
            self.account
                .terminal
                .retain(|_, at| cx.now - *at < 300_000.0);
            self.account.filled.retain(|id, _| {
                self.account.terminal.contains_key(id) || cx.store.order(id).is_some()
            });
            self.settling.retain(|id| {
                self.account.terminal.contains_key(id) || cx.store.order(id).is_some()
            });
            // Deferred metadata follows the same bounded lifetime as execution watermarks.
            self.account.pending_executions.retain(|id, _| {
                self.account.terminal.contains_key(id) || cx.store.order(id).is_some()
            });
            // A slow reply must not be superseded every tick (stale serials are
            // dropped), so poll again only once the last balance read finished.
            // A read lost without any answer cannot stall polling forever.
            let live = self.account.private_live
                && self
                    .sockets
                    .iter()
                    .any(|s| matches!(s.feed, Feed::Private) && cx.socket_epoch(s.id).is_some());
            let due = !live
                || self.account.balance_due
                || self.account.count.is_multiple_of(LIVE_BALANCE_TICKS);
            if due
                && (self.account.balance_answered == self.account.serials[0]
                    || cx.now - self.account.balance_polled_at >= BALANCE_STALL_MS)
            {
                self.account.balance_due = false;
                self.read_axis(cx, Axis::Balance);
            }
            self.account.count += 1;
            if self.account.count.is_multiple_of(32) {
                for a in [Axis::Positions, Axis::Orders, Axis::Tpsl] {
                    self.read_axis(cx, a);
                }
            }
            self.account.tick = Some(cx.set_timer(TICK_MS));
            return true;
        }
        for axis in [Axis::Balance, Axis::Positions, Axis::Orders] {
            let i = axis.index();
            if self.account.timers[i] == Some(timer) {
                self.account.timers[i] = None;
                self.read_axis(cx, axis);
                if axis == Axis::Orders {
                    self.read_axis(cx, Axis::Tpsl);
                }
                return true;
            }
        }
        false
    }
    pub(crate) fn account_item(&mut self, cx: &mut Cx<'_, Pending>, read: &mut Read, item: &str) {
        let result = match read.axis {
            Axis::Positions => serde_json::from_str::<PositionRow<'_>>(item).map(|p| {
                if p.symbol.is_empty() || !p.has_quantity() {
                    read.reject_position(cx, item);
                    return;
                }
                let qty = p.quantity();
                let side = if p.side.eq_ignore_ascii_case("BUY")
                    || p.side.eq_ignore_ascii_case("LONG")
                    || (p.side.eq_ignore_ascii_case("BOTH") && qty >= 0.0)
                {
                    PositionSide::Long
                } else {
                    PositionSide::Short
                };
                let mode = if p.position_mode.eq_ignore_ascii_case("ONE_WAY") {
                    PositionMode::Oneway
                } else {
                    PositionMode::Hedged
                };
                let id = if mode == PositionMode::Oneway {
                    p.symbol.to_string()
                } else {
                    position_key(&p.symbol, side)
                };
                let setting = cx.store.setting(&p.symbol);
                let margin = match p.margin_mode.to_ascii_uppercase().as_str() {
                    "ISOLATION" | "ISOLATED" => Some(MarginType::Isolated),
                    "CROSS" => Some(MarginType::Cross),
                    _ => setting.and_then(|s| s.margin_type),
                };
                let key = position_key(&p.symbol, side);
                read.position_admitted.push(PositionAdmission {
                    id: id.clone(),
                    symbol: p.symbol.to_string(),
                    route: key.clone(),
                    mode,
                });
                if !p.position_id.is_empty() {
                    read.identities.push((key, p.position_id.to_string()));
                }
                if qty != 0.0 || p.notional() != 0.0 {
                    read.positions.push(Position {
                        id,
                        symbol: p.symbol.to_string(),
                        side,
                        entry_price: p.entry(),
                        notional: p.notional(),
                        leverage: if p.leverage.0 != 0.0 {
                            p.leverage.0
                        } else {
                            setting.map_or(10.0, |s| s.leverage)
                        },
                        margin_type: margin,
                        position_mode: Some(mode),
                        unrealized_pnl: p.unrealized_pnl.0,
                        // Reported net of fees AND funding. Never subtract either again.
                        realized_pnl: Some(p.realized_pnl.0),
                        contracts: qty.abs(),
                        liquidation_price: p.liq_price.0,
                        margin_size: None,
                        last_update: None,
                    });
                }
                let _ = (p.fee, p.funding, &p.event);
            }),
            Axis::Orders | Axis::Tpsl => serde_json::from_str::<OrderRow<'_>>(item).map(|o| {
                if o.order_id.is_empty() || o.symbol.is_empty() {
                    read.reject_order(cx, item);
                    return;
                }
                if read.axis == Axis::Tpsl
                    && !self.account.terminal.contains_key(o.order_id.as_ref())
                    && self.closing_side(cx.store, &o).is_none()
                {
                    return self.hold_unplaced_tpsl(cx, read, &o, item);
                }
                read.order_accepted.insert(o.order_id.to_string());
                if self.account.terminal.contains_key(o.order_id.as_ref()) {
                    return;
                }
                if read.axis == Axis::Orders {
                    read.baselines.push((o.order_id.to_string(), o.trade_qty.0));
                }
                let (orders, native) = self.map_orders(cx, &o, read.axis == Axis::Tpsl, false);
                self.account.legs.remove(o.client_id.as_ref());
                read.orders.extend(orders);
                read.native.extend(native);
            }),
            Axis::Balance => return,
        };
        if result.is_err() {
            if read.axis == Axis::Positions {
                read.reject_position(cx, item);
            } else if matches!(read.axis, Axis::Orders | Axis::Tpsl) {
                read.reject_order(cx, item);
            } else {
                read.invalid = true;
            }
        }
    }
    pub(crate) fn read_current(&self, store: &safe_cex_engine::Store, read: &Read) -> bool {
        let slot = match read.axis {
            Axis::Balance => 0,
            Axis::Positions => 1,
            Axis::Orders => 2,
            Axis::Tpsl => 3,
        };
        if read.serial != self.account.serials[slot] {
            return false;
        }
        if read.axis == Axis::Balance && read.after.is_none() {
            read.balance_write_revision == self.account.balance_write_revision
        } else if read.axis == Axis::Positions && read.after.is_none() {
            read.position_write_revision == self.account.position_write_revision
        } else if read.axis.order_slot().is_some() {
            read.orders_current(store)
                && (read.after.is_none()
                    || read.generation == self.account.generations[read.axis.index()])
        } else {
            read.generation == self.account.generations[read.axis.index()]
        }
    }
    pub(crate) fn account_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: Read,
        response: Option<&Response<'_>>,
    ) {
        if let Some(response) = response {
            let signature = crate::recovery::native(response) == Some(10007);
            if signature && !self.account.signature_retried {
                // The read recovery below sends it again, freshly signed.
                self.account.signature_retried = true;
            } else {
                cx.startup_read_refused(&crate::recovery::failed(response));
            }
        }
        self.position_answered(cx, &read);
        self.order_answered(cx, &read);
        if read.axis == Axis::Balance {
            self.account.balance_answered = self.account.balance_answered.max(read.serial);
        }
        if self.read_current(cx.store, &read) {
            self.account.recovery.failed(
                cx,
                crate::recovery::Key::Axis(read.axis),
                response.map_or(0.0, crate::recovery::pause),
            );
            crate::recovery::notice(cx, response);
            if read.axis == Axis::Positions {
                let error = response.map_or_else(
                    || {
                        self.account
                            .read_error
                            .take()
                            .unwrap_or_else(|| VenueError::new("Bitunix positions read failed"))
                    },
                    crate::recovery::failed,
                );
                let serial = read.serial as u32;
                self.account.fresh_positions.failed(cx, 0, serial, &error);
                self.read_fresh_positions_again(cx, serial);
            }
        }
        if let Some(command) = read.after {
            self.prepared(cx, command, false, None);
        }
    }
    pub(crate) fn settings_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: &str,
        write_revision: u64,
        serial: u64,
        response: Option<&Response<'_>>,
    ) {
        if !self.account.recovery.settings_current(symbol, serial) {
            return;
        }
        self.trading.settings_unread(&format!("symbol:{symbol}"));
        self.account.symbol_settings.remove(symbol);
        let key = crate::recovery::Key::Settings(symbol.into());
        if write_revision != self.account.position_write_revision {
            self.account.recovery.defer(cx, key, cx.now + 1000.0);
            return;
        }
        self.account
            .recovery
            .failed(cx, key, response.map_or(0.0, crate::recovery::pause));
        crate::recovery::notice(cx, response);
        self.account.settings_ended.insert(symbol.into());
    }
    pub(crate) fn account_auth(
        &self,
        pending: &Pending,
        response: &Response<'_>,
        store: &safe_cex_engine::Store,
    ) -> Option<safe_cex_engine::AuthOutcome> {
        use safe_cex_engine::AuthOutcome::{Accepted, Rejected};
        let rejected = crate::recovery::refused(response);
        let success = crate::recovery::success(response);
        match pending {
            Pending::Private(read) if self.read_current(store, read) => {
                let outcome = if rejected {
                    Some(Rejected)
                } else if success {
                    if read.axis == Axis::Balance {
                        data(response.body)
                            .ok()
                            .and_then(|body| extract_account(body, 0))
                            .map(|_| Accepted)
                    } else {
                        safe_cex_engine::AuthOutcome::accepted_list(response, crate::recovery::LIST)
                    }
                } else {
                    None
                };
                match read.axis {
                    Axis::Orders => self.account.recovery.orders_auth.report(0, outcome),
                    Axis::Tpsl => self.account.recovery.orders_auth.report(1, outcome),
                    _ => outcome,
                }
            }
            Pending::SymbolSettings {
                symbol,
                write_revision,
                serial,
                ..
            } if *write_revision == self.account.position_write_revision
                && self.account.recovery.settings_current(symbol, *serial) =>
            {
                let outcome = if rejected {
                    Some(Rejected)
                } else {
                    decode_symbol_settings(response).map(|_| Accepted)
                };
                self.account.recovery.settings_auth(symbol, outcome)
            }
            _ => None,
        }
    }
    pub(crate) fn account_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut read: Read,
        response: Response<'_>,
    ) {
        self.position_answered(cx, &read);
        self.order_answered(cx, &read);
        if read.axis == Axis::Balance {
            self.account.balance_answered = self.account.balance_answered.max(read.serial);
        }
        if !self.read_current(cx.store, &read) {
            self.debounce(cx, read.axis);
            return;
        }
        let body = match data(response.body) {
            Ok(b)
                if crate::recovery::success(&response)
                    && !read.invalid
                    && (read.axis != Axis::Balance || extract_account(b, 0).is_some()) =>
            {
                b
            }
            _ => {
                self.account_failed(cx, read, Some(&response));
                return;
            }
        };
        self.account
            .recovery
            .succeeded(cx, &crate::recovery::Key::Axis(read.axis));
        if !cx.store.loaded().orders && read.partial_orders() {
            cx.notice(
                Level::Warn,
                code::SNAPSHOT_DISCARDED,
                "Bitunix partial initial orders cannot establish readiness",
            );
            self.debounce(cx, Axis::Orders);
            return;
        }
        if !cx.store.loaded().orders && matches!(read.axis, Axis::Orders | Axis::Tpsl) {
            let slot = usize::from(read.axis == Axis::Tpsl);
            self.account.initial_orders[slot] = Some(read);
            if self.account.initial_orders.iter().all(Option::is_some) {
                for slot in 0..2 {
                    if self.account.initial_orders[slot].as_ref().is_some_and(|r| {
                        !r.orders_current(cx.store)
                            || r.partial_orders()
                            || (r.after.is_some() && r.generation != self.account.generations[2])
                            || r.serial
                                != self.account.serials[if r.axis == Axis::Orders { 2 } else { 3 }]
                    }) {
                        self.account.initial_orders[slot] = None;
                        self.debounce(cx, Axis::Orders);
                        return;
                    }
                }
                let mut regular = self.account.initial_orders[0].take().unwrap();
                let mut tpsl = self.account.initial_orders[1].take().unwrap();
                #[cfg(not(target_arch = "wasm32"))]
                let asked = [regular.issued, tpsl.issued];
                let tokens = [
                    regular.order_token.take().unwrap(),
                    tpsl.order_token.take().unwrap(),
                ];
                if !cx.store.commit_orders_snapshot(tokens, |current| {
                    let regular_rows = self.apply_orders_snapshot(current, regular);
                    self.apply_orders_snapshot(&regular_rows, tpsl)
                }) {
                    self.debounce(cx, Axis::Orders);
                } else {
                    #[cfg(not(target_arch = "wasm32"))]
                    for (slot, asked) in asked.into_iter().enumerate() {
                        self.account.list_landed(cx.store, slot, asked);
                    }
                    self.prune_lost_protection_ids(cx.store);
                    self.read_untyped_fills(cx);
                }
            }
            return;
        }
        match read.axis {
            Axis::Balance => {
                let result =
                    extract_account(body, 0).ok_or_else(|| "missing Bitunix account".to_string());
                match result {
                    Ok(a) => {
                        self.trading.settings_observed("mode", read.serial);
                        let previous = cx.store.hedged();
                        let hedged = !a.position_mode.eq_ignore_ascii_case("ONE_WAY");
                        cx.store.set_hedged(hedged);
                        cx.store.set_balance(Balance {
                            free: a.available.unwrap_or_default().0,
                            used: a.margin.unwrap_or_default().0,
                            total: a.available.unwrap_or_default().0
                                + a.margin.unwrap_or_default().0
                                + a.frozen.unwrap_or_default().0,
                            upnl: if a.cross_unrealized_pnl.is_some()
                                || a.isolation_unrealized_pnl.is_some()
                            {
                                a.cross_unrealized_pnl.unwrap_or_default().0
                                    + a.isolation_unrealized_pnl.unwrap_or_default().0
                            } else {
                                a.unrealized_pnl.unwrap_or_default().0
                            },
                        });
                        if previous != hedged {
                            self.debounce(cx, Axis::Positions);
                            self.debounce(cx, Axis::Orders);
                        }
                    }
                    Err(e) => cx.notice(Level::Warn, code::STREAM_MALFORMED, e.to_string()),
                }
            }
            Axis::Positions => {
                let serial = read.serial as u32;
                let rejected = read.position_rejected.any();
                if !rejected {
                    self.account.positions_answered = read.serial;
                }
                if rejected {
                    let error = VenueError::new("Bitunix positions: a row could not be mapped");
                    self.account.fresh_positions.failed(cx, 0, serial, &error);
                }
                if rejected && !cx.store.loaded().positions {
                    cx.notice(
                        Level::Warn,
                        code::SNAPSHOT_DISCARDED,
                        "Bitunix partial initial positions cannot establish readiness",
                    );
                    self.debounce(cx, Axis::Positions);
                    return;
                }
                read.position_admitted
                    .retain(|p| !read.position_rejected.conflicts(&p.symbol));
                read.positions
                    .retain(|p| !read.position_rejected.conflicts(&p.symbol));
                let admitted_ids: HashSet<_> = read
                    .position_admitted
                    .iter()
                    .map(|p| p.id.as_str())
                    .collect();
                let admitted_routes: HashSet<_> = read
                    .position_admitted
                    .iter()
                    .map(|p| p.route.as_str())
                    .collect();
                let mut held: Vec<_> = cx
                    .store
                    .positions()
                    .iter()
                    .filter(|p| {
                        read.position_rejected.holds(&p.symbol)
                            && !admitted_ids.contains(p.id.as_str())
                    })
                    .cloned()
                    .collect();
                if read.position_rejected.any() {
                    let mut modes = read
                        .position_admitted
                        .iter()
                        .map(|p| p.mode)
                        .chain(held.iter().filter_map(|p| p.position_mode));
                    if let Some(first) = modes.next()
                        && modes.any(|mode| mode != first)
                    {
                        cx.notice(Level::Warn, code::SNAPSHOT_DISCARDED, "Bitunix partial positions disagree on position mode; keeping last snapshot");
                        self.debounce(cx, Axis::Positions);
                        return;
                    }
                }
                let mut identities: HashMap<_, _> = read
                    .identities
                    .into_iter()
                    .filter(|(key, _)| admitted_routes.contains(key.as_str()))
                    .collect();
                for (key, native) in &self.account.position_ids {
                    let symbol = key
                        .strip_suffix(":long")
                        .or_else(|| key.strip_suffix(":short"));
                    if symbol.is_some_and(|symbol| read.position_rejected.holds(symbol))
                        && !admitted_routes.contains(key.as_str())
                    {
                        identities.insert(key.clone(), native.clone());
                    }
                }
                for p in &read.positions {
                    cx.store.update_setting(&p.symbol, |s| {
                        s.leverage = p.leverage;
                        s.margin_type = p.margin_type;
                    });
                }
                self.account.position_ids = identities;
                let placed: HashSet<_> = self.account.position_ids.values().collect();
                (self.account.unplaced_positions).retain(|id, _| !placed.contains(id));
                held.extend(read.positions);
                cx.store.set_positions(held);
                cx.store.reconcile_positions_except(
                    read.generation == self.account.generations[1],
                    read.position_rejected.unproven(),
                );
                if !rejected {
                    self.account.fresh_positions.committed(cx, 0, serial, &[]);
                }
                self.read_axis(cx, Axis::Tpsl);
                self.read_fresh_positions_again(cx, serial);
            }
            Axis::Orders | Axis::Tpsl => {
                self.commit_orders(cx, read);
            }
        }
    }
    fn commit_orders(&mut self, cx: &mut Cx<'_, Pending>, mut read: Read) {
        let Some(token) = read.order_token.take() else {
            return;
        };
        let mut unproven = read.order_rejected.unproven().to_vec();
        if read.order_newer.overflowed() {
            unproven.push(String::new());
        }
        let (reconcile, slot, serial, epoch) = (
            read.reconcile,
            usize::from(read.axis == Axis::Tpsl),
            read.serial,
            read.epoch,
        );
        #[cfg(not(target_arch = "wasm32"))]
        let whole = (!read.partial_orders()).then_some(read.issued);
        let part = match read.axis {
            _ if read.partial_orders() => "",
            Axis::Tpsl => "tpsl",
            _ => "regular",
        };
        if !cx.store.commit_orders_snapshot_part(
            [token],
            Some((part, &["regular", "tpsl"])),
            |current| self.apply_orders_snapshot(current, read),
        ) {
            self.debounce(cx, Axis::Orders);
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(asked) = whole {
            self.account.list_landed(cx.store, slot, asked);
        }
        if std::mem::take(&mut self.account.legs_behind) {
            self.debounce(cx, Axis::Orders);
        }
        self.prune_lost_protection_ids(cx.store);
        if slot == 1 {
            self.account.tpsl_listed = cx.now;
        }
        self.read_untyped_fills(cx);
        // A slot counts only when its own clean snapshot pays the debt. The
        // release reports from the earlier slot's dispatch epoch, so a mark
        // made after either census began survives it.
        if reconcile && self.account.owed[slot].is_some_and(|owed| serial >= owed) {
            self.account.owed[slot] = None;
            self.account.paid[slot] = Some(epoch);
            self.account.paid_unproven.extend(unproven);
            if let [Some(regular), Some(tpsl)] = self.account.paid {
                self.account.paid = [None, None];
                let unproven = std::mem::take(&mut self.account.paid_unproven);
                cx.orders_reconciled_except(&unproven, regular.min(tpsl));
            }
        }
    }
    fn prune_lost_protection_ids(&mut self, store: &safe_cex_engine::Store) {
        self.account
            .lost_protection_ids
            .retain(|id, _| store.lost_order(id).is_some());
    }

    fn apply_orders_snapshot(&mut self, current: &[Order], mut read: Read) -> Vec<Order> {
        let tpsl = read.axis == Axis::Tpsl;
        read.order_accepted
            .retain(|raw| !read.order_rejected.conflicts(raw) && !read.order_newer.holds(raw));
        let incoming_raw: HashMap<_, _> = read
            .native
            .iter()
            .map(|(id, meta)| (id.as_str(), meta.raw_id.as_str()))
            .collect();
        read.orders.retain(|row| {
            let raw = incoming_raw
                .get(row.id.as_str())
                .copied()
                .unwrap_or(&row.id);
            !read.order_rejected.conflicts(raw) && !read.order_newer.holds(raw)
        });
        read.baselines
            .retain(|(raw, _)| read.order_accepted.contains(raw));
        let optimistic: std::collections::HashSet<_> = current
            .iter()
            .filter(|o| matches!(o.status, OrderStatus::Creating | OrderStatus::Canceling))
            .map(|o| o.id.clone())
            .collect();
        read.orders.retain(|o| !optimistic.contains(&o.id));
        read.native.retain(|(id, meta)| {
            !optimistic.contains(id)
                && !read.order_rejected.conflicts(&meta.raw_id)
                && !read.order_newer.holds(&meta.raw_id)
        });
        let mut orders: Vec<_> = current
            .iter()
            .filter(|o| {
                optimistic.contains(&o.id)
                    || self.account.native.get(&o.id).is_some_and(|n| {
                        !n.attached
                            && (o.kind == OrderType::StopLoss || o.kind == OrderType::TakeProfit)
                    }) != tpsl
                    || {
                        let raw = self
                            .account
                            .native
                            .get(&o.id)
                            .map_or(o.id.as_str(), |meta| meta.raw_id.as_str());
                        read.order_newer.holds(raw)
                            || read.order_rejected.holds(raw) && !read.order_accepted.contains(raw)
                    }
            })
            .cloned()
            .collect();
        let retained: std::collections::HashSet<_> = orders.iter().map(|o| o.id.clone()).collect();
        if tpsl {
            for row in current.iter().filter(|row| {
                !retained.contains(&row.id)
                    && matches!(row.kind, OrderType::TakeProfit | OrderType::StopLoss)
            }) {
                if let Some(native) = self.account.native.get(&row.id) {
                    self.account
                        .lost_protection_ids
                        .insert(row.id.clone(), native.raw_id.clone());
                }
            }
        }
        if !tpsl {
            for (_, n) in &mut read.native {
                if self.account.legs_settled(&n.raw_id, read.issued) {
                    continue;
                }
                let entry = self.account.native.get(&n.raw_id);
                n.legs_unread = Some(entry.and_then(|n| n.legs_unread).unwrap_or_default());
                self.account.legs_behind = true;
            }
        }
        self.account.native.retain(|id, _| retained.contains(id));
        for (id, baseline) in read.baselines {
            // A snapshot must not consume an observed execution awaiting price or side.
            if self.account.pending_executions.contains_key(&id) {
                continue;
            }
            let previous = self.account.filled.entry(id).or_insert(baseline);
            *previous = previous.max(baseline);
        }
        if tpsl {
            // A live update may have named a whole-position order after this read was mapped (TEAL-939).
            let proven = &self.account.full_position_ids;
            let whole: Vec<_> = read
                .native
                .iter()
                .filter(|(_, n)| {
                    proven.contains(&n.raw_id) || (n.full_position && n.untyped_size.is_none())
                })
                .map(|(_, n)| (n.raw_id.clone(), n.position_id.clone()))
                .collect();
            for (id, native) in &mut read.native {
                if native.untyped_size.is_some() {
                    if proven.contains(&native.raw_id) {
                        native.untyped_size = None;
                    } else if self.account.sized_ids.contains(&native.raw_id)
                        // "Each position can only have one Position TP/SL Order".
                        || (!native.position_id.is_empty()
                            && whole.iter().any(|(_, position)| *position == native.position_id))
                    {
                        for row in read.orders.iter_mut().filter(|row| row.id == *id) {
                            native.list_sized(row);
                        }
                        native.untyped_size = None;
                        native.full_position = false;
                    }
                } else if !native.full_position && proven.contains(&native.raw_id) {
                    native.full_position = true;
                    for row in read.orders.iter_mut().filter(|row| row.id == *id) {
                        row.amount = 0.0;
                        row.remaining = 0.0;
                    }
                }
            }
        }
        if tpsl {
            list_one_whole(&mut read.native, &mut read.orders);
        }
        orders.extend(read.orders);
        self.remember_full_positions(&read.native);
        self.account.native.extend(read.native);
        if tpsl {
            let native = &self.account.native;
            let listed = |raw: &String| native.values().any(|n| n.raw_id == *raw);
            self.account.sized_ids.retain(|raw| listed(raw));
            self.account.sizes_checked.retain(|raw, _| listed(raw));
        }
        orders
    }
    /// Whether another order could just as well be the position's own TP/SL as this unproven one.
    pub(crate) fn rivals_unproven(&self, n: &NativeOrder) -> bool {
        self.account
            .native
            .values()
            .any(|other| n.shares_position(other))
    }
    /// A TP/SL order gained a leg (a position TP/SL holds both under one id): list both legs
    /// under their derived ids instead of updating the single leg already listed (AGT-71).
    /// A leg absent from the push is kept; the follow-up read settles removals.
    fn list_added_tpsl_leg(&mut self, cx: &mut Cx<'_, Pending>, o: &OrderRow<'_>, raw: &str) {
        let listed: Vec<(String, OrderType)> = cx
            .store
            .orders()
            .iter()
            .filter(|r| {
                r.status == OrderStatus::Open
                    && self.account.native_order_id(&r.id, true) == raw
                    && self
                        .account
                        .native
                        .get(&r.id)
                        .is_none_or(|native| !native.attached)
            })
            .map(|r| (r.id.clone(), r.kind))
            .collect();
        let Some(known) = listed
            .iter()
            .find_map(|(id, _)| self.account.native.get(id))
            .cloned()
        else {
            return;
        };
        let has = |kind| listed.iter().any(|(_, k)| *k == kind);
        // Only a listed leg is carried over: one being cancelled is absent on purpose (TEAL-1104).
        let kept = |kind, price: Option<f64>| price.filter(|_| has(kind));
        let tp = o
            .tp_price
            .map(|n| n.0)
            .or(kept(OrderType::TakeProfit, known.tp));
        let sl = o
            .sl_price
            .map(|n| n.0)
            .or(kept(OrderType::StopLoss, known.sl));
        if (tp.is_none() || has(OrderType::TakeProfit))
            && (sl.is_none() || has(OrderType::StopLoss))
        {
            return;
        }
        let stop_text = |stop: Option<StopTriggerType>| match stop {
            Some(StopTriggerType::MarkPrice) => "MARK_PRICE",
            _ => "LAST_PRICE",
        };
        let pick = |pushed: &Str<'_>, known: Option<StopTriggerType>| -> Str<'static> {
            if pushed.is_empty() {
                Str::Borrowed(stop_text(known))
            } else {
                Str::Owned(pushed.to_string())
            }
        };
        let merged = OrderRow {
            symbol: o.symbol.clone(),
            order_id: o.order_id.clone(),
            position_id: if o.position_id.is_empty() {
                Str::Owned(known.position_id.clone())
            } else {
                o.position_id.clone()
            },
            side: o.side.clone(),
            kind: if o.kind.is_empty() && known.full_position {
                Str::Borrowed("POSITION_TPSL")
            } else {
                o.kind.clone()
            },
            mtime: o.mtime.clone(),
            tp_price: tp.map(Num),
            sl_price: sl.map(Num),
            tp_stop_type: pick(&o.tp_stop_type, known.tp_stop),
            sl_stop_type: pick(&o.sl_stop_type, known.sl_stop),
            tp_order_type: o.tp_order_type.clone(),
            sl_order_type: o.sl_order_type.clone(),
            tp_qty: o.tp_qty,
            sl_qty: o.sl_qty,
            tp_order_price: o.tp_order_price,
            sl_order_price: o.sl_order_price,
            ..OrderRow::default()
        };
        let (rows, mut native) = self.map_orders(cx, &merged, true, true);
        if o.kind.is_empty() {
            for (_, n) in &mut native {
                n.untyped_size = known.untyped_size;
            }
        }
        let stale: Vec<&str> = listed
            .iter()
            .map(|(id, _)| id.as_str())
            .filter(|id| !rows.iter().any(|r| r.id == *id))
            .collect();
        cx.store.remove_orders(&stale);
        for id in &stale {
            self.account.native.remove(*id);
        }
        for row in rows {
            cx.store.upsert_order(row);
        }
        self.remember_full_positions(&native);
        self.account.native.extend(native);
    }
    pub(crate) fn remember_full_positions(&mut self, native: &[(String, NativeOrder)]) {
        self.account.full_position_ids.extend(
            native
                .iter()
                .filter(|(_, n)| n.full_position && n.untyped_size.is_none())
                .map(|(_, n)| n.raw_id.clone()),
        );
    }
    /// A typed push or the position's fills prove an untyped TP/SL sized: list it so.
    fn prove_sized(&mut self, cx: &mut Cx<'_, Pending>, raw: &str) {
        if self.account.full_position_ids.contains(raw) {
            return;
        }
        self.account.sized_ids.insert(raw.to_owned());
        for (id, native) in &mut self.account.native {
            if native.raw_id == raw && native.untyped_size.is_some() {
                cx.store.update_order(id, |row| native.list_sized(row));
                native.untyped_size = None;
                native.full_position = false;
            }
        }
    }
    /// The list gives a position TP/SL the size its position had when it was placed, and no
    /// later add, close or edit changes that (live 2026-12-23). So an untyped order whose size
    /// the position never had is a sized one. Reads one position's fills at a time (TEAL-972).
    pub(crate) fn read_untyped_fills(&mut self, cx: &mut Cx<'_, Pending>) {
        if self
            .account
            .fills_read
            .is_some_and(|sent| cx.now < sent + ORDER_STALL_MS)
        {
            return;
        }
        let Some((position_id, symbol)) = self.account.native.iter().find_map(|(id, n)| {
            let size = n.untyped_size?;
            let row = cx.store.order(id)?;
            let held = self.position_size(cx.store, &n.position_id)?;
            (self
                .account
                .sizes_checked
                .get(&n.raw_id)
                .is_none_or(|at| *at < self.account.tpsl_listed)
                && !self.account.full_position_ids.contains(&n.raw_id)
                && !self.account.terminal.contains_key(&n.raw_id)
                && !same_size(held, size))
            .then(|| (n.position_id.clone(), row.symbol.clone()))
        }) else {
            return;
        };
        if self
            .account
            .recovery
            .blocked(cx, &crate::recovery::Key::Fills)
        {
            return;
        }
        self.account.fills_read = Some(cx.now);
        let params = Params::default()
            .str("limit", "100")
            .str("positionId", &position_id)
            .str("symbol", &symbol);
        let pending = Pending::PositionFills {
            position_id,
            custody: None,
        };
        self.signed_request(cx, TRADES, params, pending);
    }
    fn position_size(&self, store: &safe_cex_engine::Store, position_id: &str) -> Option<f64> {
        store
            .positions()
            .iter()
            .find(|p| {
                self.account
                    .position_ids
                    .get(&position_key(&p.symbol, p.side))
                    .is_some_and(|id| id == position_id)
            })
            .map(|p| p.contracts)
    }
    pub(crate) fn position_fills_answer(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        position_id: &str,
        response: Option<&Response<'_>>,
    ) {
        self.account.fills_read = None;
        let key = crate::recovery::Key::Fills;
        let Some(sizes) = response
            .filter(|response| crate::recovery::success(response))
            .and_then(|response| data(response.body).ok())
            .and_then(position_sizes)
        else {
            self.account
                .recovery
                .failed(cx, key, response.map_or(0.0, crate::recovery::pause));
            return crate::recovery::notice(cx, response);
        };
        // Fills that do not add up to the position now are behind it: ask again, backing off.
        if let Some(last) = sizes.last()
            && !self
                .position_size(cx.store, position_id)
                .is_some_and(|held| same_size(held, *last))
        {
            return self.account.recovery.failed(cx, key, 0.0);
        }
        self.account.recovery.succeeded(cx, &key);
        let untyped: Vec<_> = self
            .account
            .native
            .values()
            .filter(|n| n.position_id == position_id)
            .filter_map(|n| Some((n.raw_id.clone(), n.untyped_size?)))
            .collect();
        for (raw, size) in untyped {
            if sizes.is_empty() || sizes.iter().any(|held| same_size(*held, size)) {
                self.account.sizes_checked.insert(raw, f64::INFINITY);
                continue;
            }
            match self.account.sizes_checked.get(&raw) {
                Some(at) if *at < self.account.tpsl_listed => self.prove_sized(cx, &raw),
                Some(_) => {}
                None => {
                    self.account.sizes_checked.insert(raw, cx.now);
                }
            }
            // The next list lets a second read prove it, or lists what is left whole.
            self.debounce(cx, Axis::Orders);
        }
        self.read_untyped_fills(cx);
    }
    /// The side that closes a TP/SL's position, or `None` while nothing tells it: the pending
    /// list names no side, so a guess would list a short's stop as a long's (TEAL-1509).
    fn closing_side(&self, store: &safe_cex_engine::Store, o: &OrderRow<'_>) -> Option<OrderSide> {
        let position = o.position_id.as_ref();
        let named = |ids: &HashMap<String, String>, side| {
            !position.is_empty()
                && ids
                    .get(&position_key(&o.symbol, side))
                    .is_some_and(|id| id == position)
        };
        // The list first, then what a push said of a position not listed yet.
        [&self.account.position_ids, &self.account.ws_position_ids]
            .into_iter()
            .find_map(|ids| {
                match (
                    named(ids, PositionSide::Long),
                    named(ids, PositionSide::Short),
                ) {
                    (true, false) => Some(OrderSide::Sell),
                    (false, true) => Some(OrderSide::Buy),
                    _ => None,
                }
            })
            .or_else(|| (!o.side.is_empty()).then(|| order_side(&o.side)))
            .or_else(|| {
                self.account
                    .native
                    .iter()
                    .filter(|(_, native)| native.raw_id == o.order_id.as_ref())
                    .find_map(|(id, _)| store.order(id))
                    .map(|row| row.side)
            })
    }
    /// A listed TP/SL whose position is not known yet keeps the list unproven until a positions
    /// read asked from now on answers. One that position list leaves out too closes nothing.
    fn hold_unplaced_tpsl(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: &mut Read,
        o: &OrderRow<'_>,
        item: &str,
    ) {
        let asked = self.account.serials[1];
        let before = *self
            .account
            .unplaced_positions
            .entry(o.position_id.to_string())
            .or_insert(asked);
        if self.account.positions_answered > before {
            return cx.notice(
                Level::Warn,
                code::SNAPSHOT_DISCARDED,
                "Bitunix lists a TP/SL for a position it does not list; leaving it out",
            );
        }
        read.order_rejected.skip_in(
            cx,
            order_identity(item),
            &order_row_symbol(cx.store, item),
            Level::Debug,
            "Bitunix TP/SL waits for its position",
        );
        self.debounce(cx, Axis::Positions);
    }
    pub(crate) fn map_orders(
        &self,
        cx: &Cx<'_, Pending>,
        o: &OrderRow<'_>,
        tpsl: bool,
        ws: bool,
    ) -> (Vec<Order>, Vec<(String, NativeOrder)>) {
        let raw = o.order_id.to_string();
        let known = o
            .reduce_only
            .as_ref()
            .and_then(Supported::boolean)
            .or_else(|| self.account.reduces.get(o.client_id.as_ref()).copied())
            // The private channel omits reduceOnly on UPDATE: keep this order's reconciled value.
            .or_else(|| {
                self.account
                    .native
                    .get(&raw)
                    .filter(|meta| meta.reduce_reconciled)
                    .and_then(|_| cx.store.order(&raw))
                    .map(|row| row.reduce_only)
            });
        let reduce = known.unwrap_or(false);
        let side = if tpsl {
            let Some(side) = self.closing_side(cx.store, o) else {
                return (Vec::new(), Vec::new());
            };
            side
        } else {
            order_side(&o.side)
        };
        let kind = order_type(if o.order_type.is_empty() {
            &o.kind
        } else {
            &o.order_type
        });
        let amount = o.qty.0;
        let filled = if ws {
            o.deal_amount.unwrap_or_default().0
        } else {
            o.trade_qty.0
        };
        let untyped_size = o
            .tp_qty
            .zip(o.sl_qty)
            .map(|(tp, sl)| (tp.0, sl.0))
            .filter(|(tp, sl)| {
                tpsl && !ws
                    && o.kind.is_empty()
                    && *tp > 0.0
                    && tp == sl
                    && o.tp_price.is_some()
                    && o.sl_price.is_some()
                    // A position TP/SL always executes at market.
                    && ![&o.tp_order_type, &o.sl_order_type]
                        .iter()
                        .any(|kind| kind.eq_ignore_ascii_case("LIMIT"))
                    && !self.account.full_position_ids.contains(&raw)
                    && !self.account.sized_ids.contains(&raw)
            })
            .map(|(size, _)| size);
        let message = ws && !tpsl;
        let read = (self.account.native.get(&raw)).filter(|n| message && n.legs_unread.is_none());
        // A repeated one leaves the price out too, but names the type of every leg the order still has.
        let (names_tp, names_sl) = (!o.tp_stop_type.is_empty(), !o.sl_stop_type.is_empty());
        // Our own placement's prices count only until Bitunix has reported on the order.
        let legs = read
            .map(|n| PlacedLegs {
                tp: n.tp,
                sl: n.sl,
                tp_stop: n.tp_stop,
                sl_stop: n.sl_stop,
            })
            .or_else(|| {
                let first = message && !self.account.native.contains_key(&raw);
                let placed = self.account.legs.get(o.client_id.as_ref());
                placed.filter(|_| first).cloned()
            });
        // A leg it names that we don't know was added since, one it leaves out was removed. One that
        // a repeated message names without its price may have been moved.
        let changed = legs.as_ref().is_some_and(|l| {
            let unsure = |price: bool, known: bool, named: bool| {
                !price && (known != named || named && read.is_some())
            };
            unsure(o.tp_price.is_some(), l.tp.is_some(), names_tp)
                || unsure(o.sl_price.is_some(), l.sl.is_some(), names_sl)
        });
        let legs = legs.map(|l| PlacedLegs {
            tp: l.tp.filter(|_| names_tp),
            sl: l.sl.filter(|_| names_sl),
            ..l
        });
        let legs_unread = (message && (legs.is_none() || changed))
            .then(|| LegHints {
                tp: o.tp_price.is_none() && names_tp,
                sl: o.sl_price.is_none() && names_sl,
                ..LegHints::default()
            })
            .filter(|_| o.tp_price.is_none() || o.sl_price.is_none());
        let legs = legs.unwrap_or_default();
        let native = NativeOrder {
            legs_unread,
            raw_id: raw.clone(),
            position_id: o.position_id.to_string(),
            // The pending list has no type, but only a position TP/SL lists a size for a leg it
            // does not hold; a sized TP/SL leaves that size null (live 2026-12-21, TEAL-960).
            full_position: o.kind.eq_ignore_ascii_case("POSITION_TPSL")
                || (tpsl
                    && o.kind.is_empty()
                    && (untyped_size.is_some()
                        || self.account.full_position_ids.contains(&raw)
                        || (!ws
                            && ((o.tp_qty.is_some_and(|q| q.0 > 0.0) && o.tp_price.is_none())
                                || (o.sl_qty.is_some_and(|q| q.0 > 0.0)
                                    && o.sl_price.is_none()))))),
            untyped_size,
            attached: false,
            tp: o.tp_price.map(|n| n.0).or(legs.tp),
            sl: o.sl_price.map(|n| n.0).or(legs.sl),
            tp_stop: (legs.tp_stop.filter(|_| o.tp_stop_type.is_empty()))
                .or_else(|| Some(trigger(&o.tp_stop_type))),
            sl_stop: (legs.sl_stop.filter(|_| o.sl_stop_type.is_empty()))
                .or_else(|| Some(trigger(&o.sl_stop_type))),
            tp_execution: o.tp_order_type.to_ascii_uppercase(),
            sl_execution: o.sl_order_type.to_ascii_uppercase(),
            tp_limit: o.tp_order_price.0,
            sl_limit: o.sl_order_price.0,
            reduce_reconciled: known.is_some(),
        };
        let base = Order {
            id: raw.clone(),
            parent_id: None,
            status: OrderStatus::Open,
            symbol: o.symbol.to_string(),
            kind,
            side,
            price: o.price.0,
            amount,
            filled,
            remaining: amount - filled,
            reduce_only: reduce,
            close: None,
            client_order_id: if o.client_id.is_empty() {
                None
            } else {
                Some(o.client_id.to_string())
            },
            time_in_force: Some(
                self.account
                    .tifs
                    .get(o.client_id.as_ref())
                    .copied()
                    .unwrap_or_else(|| tif(&o.effect)),
            ),
            last_update: if time_ms(&o.mtime) != 0.0 {
                time_ms(&o.mtime)
            } else {
                cx.now
            },
            // Only protection legs trigger; a plain order has no trigger basis.
            trigger_type: None,
            take_profit: None,
            stop_loss: None,
            extra: None,
        };
        let mut orders = vec![];
        let mut natives = vec![];
        if !tpsl {
            orders.push(base.clone());
            natives.push((raw.clone(), native.clone()));
        }
        for (price, qty, kind, leg, stop) in [
            (
                native.tp,
                o.tp_qty.unwrap_or_default().0,
                OrderType::TakeProfit,
                "tp",
                native.tp_stop,
            ),
            (
                native.sl,
                o.sl_qty.unwrap_or_default().0,
                OrderType::StopLoss,
                "sl",
                native.sl_stop,
            ),
        ] {
            let Some(price) = price else {
                continue;
            };
            let both = native.tp.is_some() && native.sl.is_some();
            let id = if !tpsl {
                format!("{raw}__{leg}")
            } else if both {
                format!(
                    "{raw}__{}__{leg}",
                    if o.position_id.is_empty() {
                        "position"
                    } else {
                        &o.position_id
                    }
                )
            } else {
                raw.clone()
            };
            let mut row = base.clone();
            row.id = id.clone();
            row.kind = kind;
            row.price = price;
            // A position TP/SL closes whatever the position holds, so any size the list
            // gives is dropped: 0 is how the stream lists it (TEAL-939).
            let full = tpsl && native.full_position;
            row.amount = match (full, tpsl) {
                (true, _) => 0.0,
                (_, true) => qty,
                _ => amount,
            };
            row.filled = 0.0;
            row.remaining = row.amount;
            row.side = if tpsl { side } else { side.opposite() };
            // Every TP/SL closes: unmarked, a long's stop reads as a short entry (TEAL-1145).
            row.reduce_only = true;
            row.trigger_type = stop;
            // A caller ID names exactly one order: the parent, not its virtual legs.
            if !tpsl {
                row.client_order_id = None;
            } else if let Some(mark) = self.separate_mark(&raw) {
                row.client_order_id = Some(mark);
            }
            row.time_in_force = if tpsl {
                None
            } else {
                Some(TimeInForce::GoodTillCancel)
            };
            let mut n = native.clone();
            n.attached = !tpsl;
            orders.push(row);
            natives.push((id, n));
        }
        (orders, natives)
    }
    /// Login results and pongs are engine control evidence (`sockets::control`).
    pub(crate) fn private_message(&mut self, cx: &mut Cx<'_, Pending>, m: &Message<'_>) {
        let operation = if m.op.is_empty() {
            m.ch.as_ref()
        } else {
            m.op.as_ref()
        };
        if operation == "position" {
            cx.store.invalidate_positions();
            self.account.balance_due = true;
            self.account.generations[1] += 1;
            self.debounce(cx, Axis::Positions);
        }
        let Some(raw) = m.data else {
            if matches!(operation, "order" | "tpsl") {
                self.observe_order(cx, m.ch == "tpsl", None, false);
                self.account.generations[2] += 1;
                self.debounce(cx, Axis::Orders);
                row_skipped(
                    cx,
                    Level::Warn,
                    "Bitunix order event missing data; keeping cached families",
                );
            }
            return;
        };
        let text = raw.get();
        match operation {
            "balance" => {
                self.account.balance_due = true;
                self.account.generations[0] += 1;
                self.debounce(cx, Axis::Balance);
            }
            "position" => {
                if let Ok(p) = serde_json::from_str::<PositionRow<'_>>(text) {
                    let side = if p.side.eq_ignore_ascii_case("BUY")
                        || p.side.eq_ignore_ascii_case("LONG")
                    {
                        PositionSide::Long
                    } else {
                        PositionSide::Short
                    };
                    let key = position_key(&p.symbol, side);
                    if p.event == "CLOSE" {
                        self.account.ws_position_ids.remove(&key);
                    } else if !p.position_id.is_empty() {
                        self.account
                            .ws_position_ids
                            .insert(key, p.position_id.to_string());
                    }
                }
            }
            "order" | "tpsl" => {
                self.account.balance_due = true;
                let tpsl = m.ch == "tpsl";
                if let Ok(o) = serde_json::from_str::<OrderRow<'_>>(text) {
                    let raw = o.order_id.as_ref();
                    // Seen here before anything filled, or created since: every fill is new.
                    let known_start = tpsl
                        || o.event == "CREATE"
                        || self.account.filled.contains_key(raw)
                        || self.account.pending_executions.contains_key(raw)
                        || cx
                            .store
                            .orders()
                            .iter()
                            .any(|row| self.account.native_order_id(&row.id, false) == raw)
                        || self.account.created_in_session(cx, time_ms(&o.ctime));
                    if !known_start && let Some(filled) = o.deal_amount.filter(|n| n.0 >= 0.0) {
                        // What it had filled may be older than the session: the next fill starts here.
                        self.account.filled.insert(raw.to_owned(), filled.0);
                    } else if !tpsl && o.event == "CREATE" {
                        self.account.filled.entry(raw.to_owned()).or_insert(0.0);
                    }
                    let emitted = self.account.filled.get(raw).copied().unwrap_or(0.0);
                    let (filled, updated, closed) = cx
                        .store
                        .orders()
                        .iter()
                        .chain(cx.store.lost_orders().filter(|_| tpsl))
                        .filter(|row| self.account.native_order_id(&row.id, tpsl) == raw)
                        .fold(
                            (emitted, 0.0_f64, false),
                            |(filled, updated, closed), row| {
                                (
                                    filled.max(row.filled),
                                    updated.max(row.last_update),
                                    closed || row.status == OrderStatus::Closed,
                                )
                            },
                        );
                    let timestamp = time_ms(&o.mtime);
                    let stale_timestamp = timestamp > 0.0 && timestamp < updated;
                    let cumulative = o.deal_amount.map(|value| value.0);
                    // Visible cumulative quantity can advance before execution metadata arrives.
                    // Recovery advances the emission watermark, even if quantity is unchanged.
                    let advancing_execution = !tpsl
                        && matches!(o.event.as_ref(), "CLOSE" | "UPDATE")
                        && cumulative.is_some_and(|value| value > emitted);
                    // Fence stale events before touching raw protection metadata too.
                    // A late terminal execution can still advance a canceled order.
                    if (!tpsl
                        && cumulative
                            .or_else(|| (o.event == "CREATE").then_some(0.0))
                            .is_some_and(|value| value < filled))
                        || (stale_timestamp && !advancing_execution)
                        || (closed && o.event == "CLOSE" && o.order_status != "FILLED")
                    {
                        self.debounce(cx, Axis::Orders);
                        return;
                    }
                    if self.account.terminal.contains_key(raw)
                        && o.event != "CLOSE"
                        && !(o.event == "UPDATE"
                            && !tpsl
                            && cumulative.is_some_and(|value| value > emitted))
                    {
                        self.debounce(cx, Axis::Orders);
                        return;
                    }
                    if tpsl && o.event == "CLOSE" && !terminal_tpsl_close(&o) {
                        self.debounce(cx, Axis::Orders);
                        return;
                    }
                    if tpsl && !raw.is_empty() && !stale_timestamp {
                        self.observe_position_protection(cx, &o);
                    }
                    if raw.is_empty() || o.symbol.is_empty() {
                        if tpsl && !raw.is_empty() && terminal_tpsl_close(&o) {
                            self.account.terminal.insert(raw.to_owned(), cx.now);
                            self.account.full_position_ids.remove(raw);
                        }
                        self.observe_order(cx, tpsl, order_identity(text), false);
                        self.account.generations[2] += 1;
                        self.debounce(cx, Axis::Orders);
                        row_skipped(cx, Level::Warn, "Bitunix order event missing identity");
                        return;
                    }
                    if !tpsl {
                        self.note_exchange_cancel(cx, &o);
                    }
                    if tpsl && o.kind.eq_ignore_ascii_case("TPSL") && o.event != "CLOSE" {
                        self.prove_sized(cx, raw);
                    }
                    // Capture the reconciled parent before CREATE can synthesize defaults.
                    let execution_parent = cx
                        .store
                        .order(raw)
                        .filter(|row| row.symbol == o.symbol.as_ref())
                        .map(|row| (row.side, row.price > 0.0));
                    // A change made outside this engine arrives like this, never with a leg's price (live
                    // 2027-01-01): a leg may have been added, moved or removed. A fill's message
                    // looks the same and may carry such a change as well.
                    let named = !o.tp_stop_type.is_empty() || !o.sl_stop_type.is_empty();
                    let unread = (!tpsl
                        && o.event == "UPDATE"
                        && (o.tp_price.is_none() || o.sl_price.is_none())
                        && (named
                            || (self.account.native.values())
                                .any(|n| n.raw_id == raw && (n.tp.is_some() || n.sl.is_some()))))
                    .then_some(LegHints {
                        either: named && o.tp_price.is_none() && o.sl_price.is_none(),
                        fill: advancing_execution,
                        ..LegHints::default()
                    });
                    if unread.is_some() {
                        self.account.note_legs_changed(raw, cx.now);
                    }
                    if !stale_timestamp {
                        for n in self.account.native.values_mut().filter(|n| n.raw_id == raw) {
                            let before = n.legs_unread;
                            n.legs_unread = unread
                                .map(|new| LegHints {
                                    fill: new.fill && before.is_none_or(|old| old.fill),
                                    ..new
                                })
                                .or(before);
                            if let Some(p) = o.tp_price {
                                n.tp = Some(p.0);
                            }
                            if let Some(p) = o.sl_price {
                                n.sl = Some(p.0);
                            }
                            if !o.tp_stop_type.is_empty() {
                                n.tp_stop = Some(trigger(&o.tp_stop_type));
                            }
                            if !o.sl_stop_type.is_empty() {
                                n.sl_stop = Some(trigger(&o.sl_stop_type));
                            }
                            if !o.tp_order_type.is_empty() {
                                n.tp_execution = o.tp_order_type.to_ascii_uppercase();
                            }
                            if !o.sl_order_type.is_empty() {
                                n.sl_execution = o.sl_order_type.to_ascii_uppercase();
                            }
                            if o.tp_order_price.0 != 0.0 {
                                n.tp_limit = o.tp_order_price.0;
                            }
                            if o.sl_order_price.0 != 0.0 {
                                n.sl_limit = o.sl_order_price.0;
                            }
                        }
                    }
                    if o.event == "CREATE"
                        && !self.account.terminal.contains_key(raw)
                        // A sparse CREATE must not manufacture a parent side for later fills.
                        && (tpsl
                            || o.side.eq_ignore_ascii_case("BUY")
                            || o.side.eq_ignore_ascii_case("SELL"))
                    {
                        let repeated = !tpsl && self.account.native.contains_key(raw);
                        let (rows, native) = self.map_orders(cx, &o, tpsl, true);
                        if !o.client_id.is_empty()
                            && let Some(effect) = known_tif(&o.effect)
                        {
                            self.account.tifs.insert(o.client_id.to_string(), effect);
                        }
                        for row in rows {
                            cx.store.upsert_order(row);
                        }
                        self.remember_full_positions(&native);
                        self.account.native.extend(native);
                        // A leg the message no longer names stays listed until the next list, but unproven.
                        let unread = self.account.native.get(raw).and_then(|n| n.legs_unread);
                        if !tpsl && unread.is_some() {
                            if repeated {
                                self.account.note_legs_changed(raw, cx.now);
                            }
                            for n in self.account.native.values_mut().filter(|n| n.raw_id == raw) {
                                n.legs_unread = unread;
                            }
                        }
                    } else if o.event != "CREATE"
                        || (!tpsl && execution_parent.is_some() && o.side.is_empty())
                    {
                        // Only the type says an order covers the whole position, and an
                        // UPDATE may be the first message to carry it (TEAL-939).
                        if tpsl && o.kind.eq_ignore_ascii_case("POSITION_TPSL") {
                            self.account.full_position_ids.insert(raw.to_owned());
                            for n in self.account.native.values_mut().filter(|n| n.raw_id == raw) {
                                n.full_position = true;
                                n.untyped_size = None;
                            }
                        }
                        let full = tpsl
                            && (self.account.full_position_ids.contains(raw)
                                || self.account.native.values().any(|n| {
                                    n.raw_id == raw && n.full_position && n.untyped_size.is_some()
                                }));
                        if o.event == "CLOSE" {
                            self.account.terminal.insert(raw.to_owned(), cx.now);
                            self.account.full_position_ids.remove(raw);
                            self.account.sized_ids.remove(raw);
                            self.account.sizes_checked.remove(raw);
                        }
                        if tpsl && o.event == "UPDATE" && !stale_timestamp {
                            self.list_added_tpsl_leg(cx, &o, raw);
                        }
                        let ids: Vec<_> = cx
                            .store
                            .orders()
                            .iter()
                            .filter(|row| {
                                if tpsl {
                                    self.account.native_order_id(&row.id, true) == raw
                                } else {
                                    row.id == raw
                                }
                            })
                            .map(|r| r.id.clone())
                            .collect();
                        for id in ids {
                            cx.store.update_order(&id, |r| {
                                let timestamp = time_ms(&o.mtime);
                                if timestamp > r.last_update {
                                    r.last_update = timestamp;
                                }
                                if o.event == "CLOSE" {
                                    if o.order_status == "FILLED" {
                                        r.status = OrderStatus::Closed;
                                    } else if r.status != OrderStatus::Closed {
                                        r.status = OrderStatus::Canceled;
                                    }
                                    if !tpsl {
                                        r.remaining = 0.0;
                                    }
                                }
                                if tpsl {
                                    let qty = if r.kind == OrderType::TakeProfit {
                                        o.tp_qty.unwrap_or_default().0
                                    } else {
                                        o.sl_qty.unwrap_or_default().0
                                    };
                                    if full {
                                        r.amount = 0.0;
                                        r.remaining = 0.0;
                                        r.reduce_only = true;
                                    } else if qty > 0.0 {
                                        r.amount = qty;
                                        r.remaining = qty;
                                    }
                                    let stop = if r.kind == OrderType::TakeProfit {
                                        &o.tp_stop_type
                                    } else {
                                        &o.sl_stop_type
                                    };
                                    if !stop.is_empty() {
                                        r.trigger_type = Some(trigger(stop));
                                    }
                                    if let Some(p) = if r.kind == OrderType::TakeProfit {
                                        o.tp_price
                                    } else {
                                        o.sl_price
                                    } {
                                        r.price = p.0;
                                    }
                                } else {
                                    if !stale_timestamp && o.price.0 != 0.0 {
                                        r.price = o.price.0;
                                    }
                                    if !stale_timestamp && o.qty.0 != 0.0 {
                                        r.amount = o.qty.0;
                                    }
                                    if let Some(cumulative) = cumulative {
                                        r.filled = r.filled.max(cumulative);
                                    }
                                    if o.event != "CLOSE"
                                        && !matches!(
                                            r.status,
                                            OrderStatus::Closed | OrderStatus::Canceled
                                        )
                                    {
                                        r.remaining = r.amount - r.filled;
                                    }
                                }
                            });
                        }
                    }
                    if !tpsl {
                        self.account.legs.remove(o.client_id.as_ref());
                        let previous = self.account.filled.get(raw).copied().unwrap_or(0.0);
                        let cumulative = cumulative.unwrap_or(previous);
                        if cumulative > previous {
                            let side = if o.side.eq_ignore_ascii_case("BUY") {
                                Some(OrderSide::Buy)
                            } else if o.side.eq_ignore_ascii_case("SELL") {
                                Some(OrderSide::Sell)
                            } else if o.side.is_empty() {
                                execution_parent.map(|(side, _)| side)
                            } else {
                                None
                            };
                            let average = o.average_price.0;
                            // Without an average a market order waits for the event that states one.
                            let limit =
                                o.price.0 > 0.0 || execution_parent.is_some_and(|(_, limit)| limit);
                            if let Some(side) = side.filter(|_| limit || average > 0.0) {
                                // Bitunix cuts its average off at the price step, so it prices an
                                // order's first fill only. Of a later one it can be far off.
                                if previous == 0.0 && average > 0.0 {
                                    cx.fill(Fill {
                                        id: None,
                                        order_id: o.order_id.to_string(),
                                        symbol: o.symbol.to_string(),
                                        side,
                                        price: num::significant15(average),
                                        amount: num::significant15(cumulative),
                                    });
                                } else {
                                    let created = time_ms(&o.ctime);
                                    let part = (previous, cumulative);
                                    self.owe_fill(cx, raw, (&o.symbol, side), created, part);
                                }
                                self.account.filled.insert(raw.to_owned(), cumulative);
                                if self
                                    .account
                                    .pending_executions
                                    .get(raw)
                                    .is_some_and(|pending| cumulative >= *pending)
                                {
                                    self.account.pending_executions.remove(raw);
                                }
                            } else {
                                // Leave the execution watermark available for a complete event.
                                self.account
                                    .pending_executions
                                    .entry(raw.to_owned())
                                    .and_modify(|pending| *pending = pending.max(cumulative))
                                    .or_insert(cumulative);
                                BackgroundCoverage::Incomplete
                                    .report(cx, "Bitunix fill metadata is not reconciled");
                            }
                        }
                    }
                    // A sparse unknown UPDATE may only carry an execution awaiting
                    // REST metadata. Keep that repair eligible. Existing family
                    // mutations and CLOSE tombstones supersede older REST instead.
                    let observed = o.event == "CREATE"
                        || timestamp > 0.0
                        || (!tpsl && (o.price.0 != 0.0 || o.qty.0 != 0.0 || cumulative.is_some()))
                        || (tpsl
                            && [o.tp_qty, o.sl_qty]
                                .into_iter()
                                .flatten()
                                .any(|q| q.0 > 0.0))
                        || o.tp_price.is_some()
                        || o.sl_price.is_some()
                        || !o.tp_stop_type.is_empty()
                        || !o.sl_stop_type.is_empty()
                        || !o.tp_order_type.is_empty()
                        || !o.sl_order_type.is_empty()
                        || o.tp_order_price.0 != 0.0
                        || o.sl_order_price.0 != 0.0;
                    if o.event == "CLOSE"
                        || (observed
                            && (cx.store.order(raw).is_some()
                                || self.account.native.values().any(|meta| meta.raw_id == raw)))
                    {
                        self.observe_order(cx, tpsl, Some(raw.to_owned()), true);
                    }
                } else {
                    self.observe_order(cx, tpsl, order_identity(text), false);
                    row_skipped(
                        cx,
                        Level::Warn,
                        "Bitunix malformed order event; keeping its cached native family",
                    );
                }
                self.account.generations[2] += 1;
                self.debounce(cx, Axis::Orders);
            }
            _ => {}
        }
    }
}

#[derive(serde::Deserialize)]
struct AccountWrapper<'a> {
    #[serde(borrow, default)]
    data: Option<&'a serde_json::value::RawValue>,
    #[serde(borrow, default)]
    result: Option<&'a serde_json::value::RawValue>,
    #[serde(borrow, default)]
    payload: Option<&'a serde_json::value::RawValue>,
    #[serde(borrow, default)]
    list: Option<&'a serde_json::value::RawValue>,
    #[serde(borrow, default)]
    rows: Option<&'a serde_json::value::RawValue>,
}
fn extract_account(text: &str, depth: u8) -> Option<Account<'_>> {
    if depth > 4 {
        return None;
    }
    if text.trim_start().starts_with('[') {
        let rows: Vec<&serde_json::value::RawValue> = serde_json::from_str(text).ok()?;
        let mut first = None;
        for row in rows {
            if let Some(a) = extract_account(row.get(), depth + 1) {
                if a.margin_coin.eq_ignore_ascii_case("USDT") {
                    return Some(a);
                }
                if first.is_none() {
                    first = Some(a);
                }
            }
        }
        return first;
    }
    if let Ok(a) = serde_json::from_str::<Account<'_>>(text)
        && (!a.margin_coin.is_empty()
            || !a.position_mode.is_empty()
            || a.available.is_some()
            || a.margin.is_some()
            || a.frozen.is_some()
            || a.cross_unrealized_pnl.is_some()
            || a.isolation_unrealized_pnl.is_some())
    {
        return Some(a);
    }
    let w: AccountWrapper<'_> = serde_json::from_str(text).ok()?;
    [w.data, w.result, w.payload, w.list, w.rows]
        .into_iter()
        .flatten()
        .find_map(|v| extract_account(v.get(), depth + 1))
}
