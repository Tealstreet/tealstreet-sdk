//! Transitions raised by a DELEGATED account's algo host (AGT-37,
//! REALTIME_EVENTS_v1 §6.3, §7): fills, algo-child order rejections, algo
//! stops and the resident's `epoch` frames (its running jobs and its end).
//! Each is a typed v1 body built through `host_notify::Draft`; see
//! `DELEGATED_RETENTION.md`.
use crate::event_link::Outbox;
use crate::host_notify::{Draft, Scope, plain_symbol};
use safe_cex_algo_grid::factory::GridJob;
use safe_cex_algo_grid::{GridSide, StopReason};
use safe_cex_algos::{AccountPort, AlgoStore, Change, CommandFuture};
use safe_cex_enforced_risk::host::client_order_id::is_auto_stop_client_order_id;
use safe_cex_engine::LogEvent;
use safe_cex_engine::engine::{Command, CommandId, Fill};
use safe_cex_engine::error::Outcome;
use safe_cex_engine::model::{OrderSide, OrderStatus, OrderType, PositionSide as Held};
use safe_cex_engine::refused_trigger::{RefusedTrigger, TriggerRefusal, Triggered};
use safe_cex_native::own_placements::{Placements, Resolved};
use serde_json::Value;
use std::cell::{Cell, Ref, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tealstreet_events::v1::{
    AccountBody, AlgoStopCause, AlgoStoppedT0, AlgoType, EpochEnd, EpochJob, FillPush, FillT0,
    FillT1, FillVerb, OrderRejectedT0, OrderSide as Side, OrderT1, PositionSide,
    STOP_BELOW_MINIMUM, STOP_INSUFFICIENT_MARGIN, STOP_REFUSED_OTHER, Source, StepSide, StopKind,
    StopRefusedT0, T1,
};
use tokio::time::Instant;

/// Fills of one order within this quiet window become one notification.
pub const FILL_DEBOUNCE: Duration = Duration::from_secs(2);
/// One `orderRejected` per algo, symbol and side in this window: a retrying
/// chase must not page the user once per attempt.
pub const REJECT_REPEAT: Duration = Duration::from_secs(60);
/// A refused stop waits this long for the position list to show that the position is closed.
pub const REFUSED_STOP_WAIT: Duration = Duration::from_secs(3);
/// Auto SL's own waits longer: Auto SL first gets to put another in its place.
pub const REFUSED_AUTO_STOP_WAIT: Duration = Duration::from_secs(10);
/// Past this many orders waiting out the debounce, the earliest is sent now.
const MAX_PENDING_FILLS: usize = 512;

/// Chase stop reasons that are an explicit client stop, never an `algoStopped`.
/// They are the literal reasons `safe_cex_chaser` and exec's nuke record; a
/// retried cancel appends `; ...` to them (`cancel_until_settled`), so callers
/// compare `base_reason`.
const CLIENT_CHASE_STOPS: [&str; 4] = [
    "User cancelled",
    safe_cex_chaser::KEPT_ORDER_STOP_REASON,
    "Client disconnected while chase was active",
    "Stopped by nuke",
];
const FINISHED_CHASE_STOPS: [&str; 2] = ["Completed", "Terminated by length condition"];

/// The account's current epoch (with jobs: start one listing them if its
/// resident has none; without: only look it up); `None` off the account plane
/// (§22) or with no epoch to name (`event_link::resident_epoch`).
pub type Epochs = Arc<dyn Fn(Option<Vec<EpochJob>>) -> Option<String> + Send + Sync>;

/// Where one account's transitions go; built only when the link is on.
#[derive(Clone)]
pub struct AlgoNotify {
    outbox: Arc<Outbox>,
    scope: Scope,
    /// Rechecked per event: a COSIGNED resident can become DELEGATED.
    delegated: Arc<dyn Fn() -> bool + Send + Sync>,
    held: Arc<AtomicBool>,
    epochs: Option<Epochs>,
    /// The last epoch named, for an end after the account object is gone.
    last_epoch: Arc<std::sync::Mutex<Option<String>>>,
    #[cfg(test)]
    wall_clock: Option<(u64, Instant)>,
}

impl AlgoNotify {
    pub fn new(
        outbox: Arc<Outbox>,
        scope: Scope,
        delegated: Arc<dyn Fn() -> bool + Send + Sync>,
        held: Arc<AtomicBool>,
    ) -> Self {
        Self {
            outbox,
            scope,
            delegated,
            held,
            epochs: None,
            last_epoch: Arc::default(),
            #[cfg(test)]
            wall_clock: None,
        }
    }

    /// Names the account's epochs; without it transitions carry no stream.
    pub fn with_epochs(mut self, epochs: Epochs) -> Self {
        self.epochs = Some(epochs);
        self
    }

    fn epoch(&self, start: Option<Vec<EpochJob>>) -> Option<String> {
        let starting = start.is_some();
        let epoch = self.epochs.as_ref().and_then(|epochs| epochs(start));
        let mut last = self.last_epoch.lock().unwrap();
        match epoch {
            Some(epoch) => {
                *last = Some(epoch.clone());
                Some(epoch)
            }
            None if !starting => last.clone(),
            None => None,
        }
    }

    fn emit(&self, draft: Draft) {
        let epoch = self.epoch(Some(Vec::new()));
        self.outbox.push(self.build(draft), epoch.as_deref());
    }

    fn held(&self) -> bool {
        self.held.load(Ordering::Relaxed)
    }

    /// `client_present` as it was when the event happened: one that waited may find a client that
    /// never saw it.
    fn emit_seen(&self, draft: Draft, client_present: bool) {
        let epoch = self.epoch(Some(Vec::new()));
        let mut event = self.build(draft);
        event.meta.client_present = Some(client_present);
        self.outbox.push(event, epoch.as_deref());
    }

    /// A fill re-derived from the venue's history (§10.4): no device showed it.
    fn emit_replayed(&self, draft: Draft) {
        let epoch = self.epoch(Some(Vec::new()));
        let mut event = self.build(draft);
        event.meta.replayed = true;
        event.meta.client_present = None;
        self.outbox.push(event, epoch.as_deref());
    }

    /// The running jobs, as `epoch` lists them; unchanged lists send nothing.
    fn list(&self, jobs: Vec<EpochJob>) {
        if let Some(epoch) = self.epoch(Some(jobs.clone())) {
            self.outbox.list(&epoch, jobs);
        }
    }

    /// The resident's end, after its last transitions (§7).
    fn end(&self, end: EpochEnd, jobs: Vec<EpochJob>) {
        if let Some(epoch) = self.epoch(None) {
            self.outbox.end(&epoch, end, jobs, self.now_ms());
        }
    }

    fn now_ms(&self) -> u64 {
        #[cfg(test)]
        if let Some((epoch_ms, start)) = self.wall_clock {
            return epoch_ms + start.elapsed().as_millis() as u64;
        }
        crate::accounts::now_ms()
    }

    fn build(&self, draft: Draft) -> tealstreet_events::v1::AccountEventV1 {
        draft.build(&self.scope, self.held(), self.now_ms())
    }

    /// Tells the hub which stops the account's resident places (TEAL-1248).
    pub(crate) fn cover_teller(&self, owner: &str) -> crate::event_link::CoverTeller {
        crate::event_link::CoverTeller::new(self.outbox.clone(), owner)
    }

    /// A resident's `risk.*` event (TEAL-984), in the same outbox and under the same
    /// DELEGATED check as its other transitions.
    pub fn push_risk(&self, source: Source, body: AccountBody) {
        if (self.delegated)() {
            self.emit(crate::host_notify::risk_event(source, body));
        } else {
            crate::state::Log::warn("risk event not sent: the account is no longer DELEGATED");
        }
    }
}

struct PendingFill {
    symbol: String,
    /// The fill's order id: on a client-keyed venue, the reusable client id
    /// the store keys its row by.
    order_id: String,
    /// Its native id was not named for its own fill (`Resolved::Latest`).
    loose: bool,
    side: OrderSide,
    filled: f64,
    /// Price times amount over the merged fills, for T1's average price.
    notional: f64,
    /// A merged fill had no price, so `notional` misses it and gives no average.
    unpriced: bool,
    /// The venue's update time of the order row after its latest fill (ms).
    occurred_at: Option<u64>,
    /// The order row (amount, filled) right after its latest fill applied, if
    /// the store still held it. Only the order's own fields share a unit.
    row: Option<(f64, f64)>,
    /// The row's identities (client order id, parent), kept for the placement
    /// claim after the venue may have removed a filled row.
    identities: Identities,
    /// TEAL-160: each merged fill's push token, in order; `None` once past the cap
    /// or once a fill without its own execution id merged in.
    tokens: Option<Vec<String>>,
    due: Instant,
}

impl PendingFill {
    fn average_price(&self) -> Option<f64> {
        (self.filled > 0.0 && self.notional > 0.0 && !self.unpriced)
            .then(|| self.notional / self.filled)
    }
}

/// A stop the venue refused as it triggered, waiting to be decided.
struct RefusedStop {
    refused: RefusedTrigger,
    due: Instant,
    /// Whether a client held the account at the refusal: only such a client got the live warning.
    client_present: bool,
}

/// Whether a current, complete position list shows that what this stop was to close is gone.
fn closed(store: &AlgoStore, refused: &RefusedTrigger) -> bool {
    let held = match refused.side {
        OrderSide::Sell => Held::Long,
        OrderSide::Buy => Held::Short,
    };
    store.loaded.is_some_and(|loaded| !loaded.positions_stale)
        && store.positions_complete_for(&refused.symbol)
        && !store.positions.iter().any(|position| {
            position.symbol == refused.symbol && position.side == held && position.contracts != 0.0
        })
}

/// Whether a current order list shows another stop of Auto SL's for the same position.
fn replaced(store: &AlgoStore, refused: &RefusedTrigger) -> bool {
    store.loaded.is_some_and(|loaded| loaded.orders)
        && !store.orders_stale_for(&refused.symbol)
        && store.orders.iter().any(|order| {
            order.symbol == refused.symbol
                && order.side == refused.side
                && order.kind == OrderType::StopLoss
                && order.status == OrderStatus::Open
                && order.id != refused.order_id
                && is_auto_stop_client_order_id(order.client_order_id.as_deref())
        })
}

/// The order's own record proves its size was met; fill amounts never do.
fn size_met((amount, filled): (f64, f64)) -> bool {
    amount > 0.0 && filled >= amount - amount * 1e-9
}

/// The chaser book's live rows, read weakly; TWAP slices carry `twap_id`.
type ActiveChases = Box<dyn Fn() -> Vec<safe_cex_chaser::ActiveChaser>>;

/// The recorded reason before any `; <retry/settlement detail>` suffix.
fn base_reason(reason: &str) -> &str {
    reason.split_once(';').map_or(reason, |(base, _)| base)
}

struct TwapSeen {
    symbol: String,
    side: Option<Side>,
    errored: bool,
}

/// The algo host's observer, on its engine thread.
pub(crate) struct Tap {
    notify: AlgoNotify,
    /// Orders this account's own clients placed (AGT-196). Another Tealstreet
    /// user connected to the same venue account sees the same fills; this is
    /// how a fill says which resident placed it.
    placements: Placements,
    /// The main loop ended: disposal's stops are not ordinary ends. Only a box
    /// stop reports them (`server_stopped`).
    ended: Cell<bool>,
    /// By (symbol, native order id): venue order ids can repeat across
    /// symbols, and on a client-keyed venue two orders can share a client id.
    fills: RefCell<HashMap<(String, String), PendingFill>>,
    /// Stops the venue refused as they triggered, oldest first.
    refused_stops: RefCell<Vec<RefusedStop>>,
    pub(crate) wake: tokio::sync::Notify,
    twaps: RefCell<HashMap<String, TwapSeen>>,
    /// Each grid by id, and whether it was last seen paused.
    grids: RefCell<HashMap<String, bool>>,
    /// TWAPs a client stop was dispatched for; removed when it is refused.
    client_stopped: RefCell<HashSet<String>>,
    rejected: RefCell<HashMap<(&'static str, String, bool), Instant>>,
    /// A TWAP slice chase reports through its TWAP, and its rejections as `twap`.
    chases: RefCell<Option<ActiveChases>>,
}

/// The other ids a stored order answers to: its client order id and parent.
/// A triggered child needs no row: the native host links it to its algo from
/// the fill's own frame (`Notice::OrderTriggered`).
#[derive(Default)]
struct Identities(Vec<String>);

fn identities(store: &AlgoStore, symbol: &str, order_id: &str) -> Option<Identities> {
    let order = store
        .orders
        .iter()
        .find(|order| order.symbol == symbol && order.id == order_id)?;
    Some(Identities(
        [order.client_order_id.clone(), order.parent_id.clone()]
            .into_iter()
            .flatten()
            .collect(),
    ))
}

fn row(store: &AlgoStore, symbol: &str, order_id: &str) -> Option<(f64, f64)> {
    store
        .orders
        .iter()
        .find(|order| order.symbol == symbol && order.id == order_id)
        .map(|order| (order.amount, order.filled))
}

fn side(side: OrderSide) -> Side {
    match side {
        OrderSide::Buy => Side::Buy,
        OrderSide::Sell => Side::Sell,
    }
}

/// The venue's update time of the order row, when it holds a real one.
fn row_time(store: &AlgoStore, symbol: &str, order_id: &str) -> Option<u64> {
    store
        .orders
        .iter()
        .find(|order| order.symbol == symbol && order.id == order_id)
        .map(|order| order.last_update)
        .filter(|at| at.is_finite() && *at >= 1.0)
        .map(|at| at as u64)
}

/// What an `epoch` frame lists (§7): each running TWAP once, by its own id,
/// and each chase that is neither stopping nor a TWAP's slice. A paused TWAP
/// is not running; an exec is never listed. The outbox adds the venue.
pub(crate) fn epoch_jobs(
    chases: &[safe_cex_chaser::ActiveChaser],
    twaps: &[Value],
) -> Vec<EpochJob> {
    let chases = chases
        .iter()
        .filter(|chase| !chase.is_stopped && chase.twap_id.is_none())
        .map(|chase| EpochJob {
            job_id: chase.id.clone(),
            venue: String::new(),
            symbol: plain_symbol(&chase.symbol),
            side: Some(side(chase.side)),
            algo: AlgoType::Chase,
        });
    let twaps = twaps
        .iter()
        .filter(|twap| twap["status"] != "paused")
        .filter_map(|twap| {
            Some(EpochJob {
                job_id: twap["id"].as_str()?.to_owned(),
                venue: String::new(),
                symbol: twap["activeMarket"]["symbol"]
                    .as_str()
                    .and_then(plain_symbol),
                side: side_of(&twap["side"]),
                algo: AlgoType::Twap,
            })
        });
    chases.chain(twaps).collect()
}

/// The grids an `epoch` frame lists: each one trading, under the side it opens with.
pub(crate) fn grid_jobs(grids: &[GridJob]) -> Vec<EpochJob> {
    let running = grids.iter().filter(|grid| !grid.paused);
    running
        .map(|grid| EpochJob {
            job_id: grid.id.clone(),
            venue: String::new(),
            symbol: plain_symbol(&grid.symbol),
            side: Some(grid_side(grid.side)),
            algo: AlgoType::Grid,
        })
        .collect()
}

fn grid_side(side: GridSide) -> Side {
    match side {
        GridSide::Long => Side::Buy,
        GridSide::Short => Side::Sell,
    }
}

/// A grid's pause or end by `reason`; `None` for what the user asked for.
fn grid_end(reason: &str) -> Option<End> {
    match reason {
        "user" => None,
        "duration" => Some(End::Finished),
        "serverRestart" | "ownerMoved" => Some(End::ServerStopped),
        _ => Some(End::Errored),
    }
}

fn side_of(value: &Value) -> Option<Side> {
    match value.as_str()? {
        "buy" => Some(Side::Buy),
        "sell" => Some(Side::Sell),
        _ => None,
    }
}

fn algo_name(algo: AlgoType) -> &'static str {
    match algo {
        AlgoType::Chase => "chase",
        AlgoType::Twap => "twap",
        AlgoType::Exec => "exec",
        AlgoType::Grid => "grid",
    }
}

/// How an algo ended, as its `algo.stopped` cause.
#[derive(Clone, Copy, PartialEq)]
enum End {
    Finished,
    Errored,
    /// The box itself stopped it: a drain, SIGTERM or a forced user drain.
    ServerStopped,
    /// Its algo feed failed; the account runs on (`algos.rs`).
    FeedFailed,
}

fn stopped(algo: AlgoType, symbol: &str, side: Option<Side>, end: End) -> AccountBody {
    AccountBody::AlgoStopped {
        t0: AlgoStoppedT0 {
            algo,
            cause: match end {
                End::Finished => AlgoStopCause::Finished,
                End::Errored | End::FeedFailed => AlgoStopCause::Error,
                End::ServerStopped => AlgoStopCause::ServerRestart,
            },
            symbol: plain_symbol(symbol),
            side: side.map(|side| match side {
                Side::Buy => StepSide::Buy,
                Side::Sell => StepSide::Sell,
            }),
        },
        t1: T1::Absent,
    }
}

impl Tap {
    pub(crate) fn new(notify: AlgoNotify, placements: Placements) -> Self {
        Self {
            notify,
            placements,
            ended: Cell::new(false),
            fills: RefCell::default(),
            refused_stops: RefCell::default(),
            wake: tokio::sync::Notify::new(),
            twaps: RefCell::default(),
            grids: RefCell::default(),
            client_stopped: RefCell::default(),
            rejected: RefCell::default(),
            chases: RefCell::default(),
        }
    }

    /// §10.4: one replayed `fill` per execution the venue still serves for a
    /// window an abnormal end lost, with the live fill's AGT-196 claim. A
    /// restarted resident's ledger is new, so `placedHere` is usually false.
    pub(crate) fn replay_fills(&self, fills: Vec<crate::event_link::replay::ReplayedFill>) {
        if !self.delegated() {
            return;
        }
        for fill in fills {
            let placed_here = safe_cex_native::own_placements::lock(&self.placements)
                .placed(&fill.symbol, &fill.order_id);
            let fill_key =
                crate::host_notify::fill_key(&self.notify.scope, &fill.symbol, &fill.order_id);
            let mut draft = Draft::new(
                fill.body(fill.symbol.clone(), fill_key, placed_here),
                fill.natural_key(),
                Source::Venue,
            );
            draft.occurred_at = Some(fill.occurred_at);
            self.notify.emit_replayed(draft);
        }
    }

    fn delegated(&self) -> bool {
        (self.notify.delegated)()
    }

    pub(crate) fn set_chases(&self, chases: ActiveChases) {
        *self.chases.borrow_mut() = Some(chases);
    }

    fn active_chases(&self) -> Vec<safe_cex_chaser::ActiveChaser> {
        self.chases
            .borrow()
            .as_ref()
            .map_or_else(Vec::new, |chases| chases())
    }

    pub(crate) fn end(&self) {
        self.ended.set(true);
    }

    /// Before dispatch: a client `twap:stop`/`twap:cleanup` or nuke is no `algoStopped`.
    /// Only a TWAP this tap has seen running is recorded.
    pub(crate) fn client_stop(&self, twap_id: &str) {
        if self.twaps.borrow().contains_key(twap_id) {
            self.client_stopped.borrow_mut().insert(twap_id.to_owned());
        }
    }

    /// A refused stop must not suppress that TWAP's later genuine end.
    pub(crate) fn client_stop_refused(&self, twap_id: &str) {
        self.client_stopped.borrow_mut().remove(twap_id);
    }

    /// Live fills from flush frames only; a rejoin snapshot never reaches here.
    pub(crate) fn record_fills(&self, fills: &[Fill], store: &AlgoStore) {
        if fills.is_empty() || !self.delegated() {
            return;
        }
        let due = Instant::now() + FILL_DEBOUNCE;
        let placements = safe_cex_native::own_placements::lock(&self.placements);
        let mut pending = self.fills.borrow_mut();
        for fill in fills {
            // On a client-keyed venue (Binance spot and portfolio margin, GRVT)
            // the order id is a reusable client id: the fill's own native id,
            // named by `OrderNativeId` in the turn that produced it, keys it,
            // so two orders sharing a client id stay two notifications. Every
            // other venue's order id is already native.
            let (key_id, loose) =
                match placements.resolve(&fill.symbol, &fill.order_id, fill.id.as_deref()) {
                    Resolved::Native => (fill.order_id.clone(), false),
                    Resolved::Fill(native) => (native, false),
                    Resolved::Latest(native) => (native, true),
                };
            let entry = pending
                .entry((fill.symbol.clone(), key_id))
                .or_insert_with(|| PendingFill {
                    symbol: fill.symbol.clone(),
                    order_id: fill.order_id.clone(),
                    loose,
                    side: fill.side,
                    filled: 0.0,
                    notional: 0.0,
                    unpriced: false,
                    occurred_at: None,
                    row: None,
                    identities: Identities::default(),
                    tokens: Some(Vec::new()),
                    due,
                });
            // Without its own execution id a fill's token can repeat (equal partials of one
            // order), so a burst holding one sends none and its push always shows.
            let executed = fill.id.as_deref().is_some_and(|id| id != fill.order_id);
            if let Some(tokens) = &mut entry.tokens {
                match &self.notify.scope.push_account {
                    Some(account)
                        if executed && tokens.len() < crate::host_notify::MAX_FILL_TOKENS =>
                    {
                        tokens.push(crate::host_notify::fill_push_token(
                            &self.notify.scope.user,
                            account,
                            fill,
                        ));
                    }
                    _ => entry.tokens = None,
                }
            }
            if fill.amount.is_finite() && fill.amount > 0.0 {
                entry.filled += fill.amount;
                if fill.price.is_finite() && fill.price > 0.0 {
                    entry.notional += fill.price * fill.amount;
                } else {
                    entry.unpriced = true;
                }
            }
            entry.row = row(store, &fill.symbol, &fill.order_id);
            if let Some(at) = row_time(store, &fill.symbol, &fill.order_id) {
                entry.occurred_at = Some(at);
            }
            if let Some(identities) = identities(store, &fill.symbol, &fill.order_id) {
                entry.identities = identities;
            }
            entry.due = due;
        }
        drop(pending);
        drop(placements);
        self.wake.notify_one();
    }

    /// A notice the venue's own refusal marked (`AccountHandle::take_refused_triggers`, TEAL-1318).
    pub(crate) fn hear(&self, notice: &LogEvent) {
        let Some(refused) = RefusedTrigger::read(notice).filter(|_| self.delegated()) else {
            return;
        };
        // The phone gets our reason alone, so the venue's own words are kept here.
        let status = notice.fields.iter().find(|(name, _)| *name == "status");
        let status = status.and_then(|(_, value)| value.as_str());
        let venue = [Some(notice.message.as_str()), status];
        let venue: Vec<&str> = venue.into_iter().flatten().collect();
        crate::state::Log::info(&format!(
            "stop refused as it triggered: {} {:?} on {}: {}",
            self.account_tag(),
            refused.refusal,
            refused.symbol,
            safe_cex_engine::diagnostic::scrub(&venue.join("; status ")).as_str()
        ));
        let wait = if is_auto_stop_client_order_id(refused.client_order_id.as_deref()) {
            REFUSED_AUTO_STOP_WAIT
        } else {
            REFUSED_STOP_WAIT
        };
        self.refused_stops.borrow_mut().push(RefusedStop {
            refused,
            due: Instant::now() + wait,
            client_present: self.notify.held(),
        });
        self.wake.notify_one();
    }

    fn account_tag(&self) -> &str {
        let digest = &self.notify.scope.account_digest;
        digest.get(..12).unwrap_or(digest)
    }

    /// Tells every refused stop whose wait is over, or all of them, unless the account proves that
    /// nobody is left without one. What it cannot prove it tells.
    fn flush_refused_stops(&self, store: &AlgoStore, all: bool) {
        let now = Instant::now();
        let ready: Vec<RefusedStop> = {
            let mut waiting = self.refused_stops.borrow_mut();
            let (ready, rest) = waiting.drain(..).partition(|stop| all || stop.due <= now);
            *waiting = rest;
            ready
        };
        for RefusedStop {
            refused,
            client_present,
            ..
        } in ready
        {
            let auto_stop = is_auto_stop_client_order_id(refused.client_order_id.as_deref());
            let silent = if closed(store, &refused) {
                Some("the position is closed")
            } else if auto_stop && replaced(store, &refused) {
                Some("Auto SL placed another")
            } else {
                None
            };
            if let Some(why) = silent {
                crate::state::Log::info(&format!(
                    "refused stop not told: {} on {}: {why}",
                    self.account_tag(),
                    refused.symbol
                ));
                continue;
            }
            if !self.delegated() {
                continue;
            }
            self.tell_refused(&refused, auto_stop, client_present);
        }
    }

    fn tell_refused(&self, refused: &RefusedTrigger, auto_stop: bool, client_present: bool) {
        let (reason, minimum_value) = match refused.refusal {
            TriggerRefusal::BelowMinimum(minimum) => (STOP_BELOW_MINIMUM, minimum),
            TriggerRefusal::InsufficientMargin => (STOP_INSUFFICIENT_MARGIN, None),
            TriggerRefusal::Other => (STOP_REFUSED_OTHER, None),
        };
        let body = AccountBody::StopRefused {
            t0: StopRefusedT0 {
                symbol: refused.symbol.clone(),
                side: match refused.side {
                    OrderSide::Sell => PositionSide::Long,
                    OrderSide::Buy => PositionSide::Short,
                },
                stop: match refused.triggered {
                    Triggered::StopLoss => StopKind::StopLoss,
                    Triggered::TakeProfit => StopKind::TakeProfit,
                    Triggered::Pair => StopKind::Pair,
                },
                reason: reason.into(),
                minimum_value,
                auto_stop,
            },
        };
        let natural_key = format!("{}\0{}", refused.symbol, refused.order_id);
        let draft = Draft {
            collapse: Some(crate::host_notify::opaque_key(
                &self.notify.scope.account_digest,
                &format!("stopRefused\0{natural_key}"),
            )),
            ..Draft::new(body, natural_key, Source::Venue)
        };
        self.notify.emit_seen(draft, client_present);
    }

    /// When a fill or a refused stop is next decided.
    pub(crate) fn next_due(&self) -> Option<Instant> {
        let stops = self.refused_stops.borrow();
        let stops = stops.iter().map(|stop| stop.due).min();
        self.next_fill_due().into_iter().chain(stops).min()
    }

    /// Sends what is due, or everything that waits.
    pub(crate) fn flush(&self, store: &AlgoStore, all: bool) {
        self.flush_refused_stops(store, all);
        self.flush_fills(store, all);
    }

    fn next_fill_due(&self) -> Option<Instant> {
        self.fills.borrow().values().map(|fill| fill.due).min()
    }

    /// Sends every order whose debounce has elapsed, or all of them.
    fn flush_fills(&self, store: &AlgoStore, all: bool) {
        let now = Instant::now();
        let mut ready: Vec<((String, String), PendingFill)> = {
            let mut pending = self.fills.borrow_mut();
            let mut ids: Vec<_> = pending
                .iter()
                .filter(|(_, fill)| all || fill.due <= now)
                .map(|(id, _)| id.clone())
                .collect();
            // Bounded: the earliest orders past the cap go now.
            if pending.len() - ids.len() > MAX_PENDING_FILLS {
                let mut rest: Vec<_> = pending
                    .iter()
                    .filter(|(id, _)| !ids.contains(id))
                    .map(|(id, fill)| (fill.due, id.clone()))
                    .collect();
                rest.sort();
                let excess = pending.len() - ids.len() - MAX_PENDING_FILLS;
                ids.extend(rest.into_iter().take(excess).map(|(_, id)| id));
            }
            ids.into_iter()
                .filter_map(|id| pending.remove(&id).map(|fill| (id, fill)))
                .collect()
        };
        ready.sort_by_key(|(_, fill)| fill.due);
        for ((symbol, key_id), mut fill) in ready {
            let order_id = fill.order_id.clone();
            if let Some(identities) = identities(store, &symbol, &order_id) {
                fill.identities = identities;
            }
            let placed_here =
                self.placed_here(&symbol, &order_id, &key_id, &fill.identities, fill.loose);
            // `filled` only on proof: an IOC/capped market order whose remainder
            // was cancelled in the fill's own batch must not read as filled.
            // Keyed by symbol and native id: per-symbol order ids (Binance
            // USDⓈ-M) and two orders under one client id never share a
            // notification.
            let (verb, natural_key) = match row(store, &symbol, &order_id).or(fill.row) {
                Some(row) if size_met(row) => {
                    (FillVerb::Filled, format!("{symbol}\0{key_id}\0filled"))
                }
                Some((_, filled)) => (
                    FillVerb::PartiallyFilled,
                    format!("{symbol}\0{key_id}\0partiallyFilled\0{filled}"),
                ),
                None => (
                    FillVerb::PartiallyFilled,
                    format!("{symbol}\0{key_id}\0partiallyFilled\0{}", fill.filled),
                ),
            };
            let quantity = (fill.filled > 0.0).then_some(fill.filled);
            // The claim: the user-independent order key and whether this account
            // placed the order (AGT-196, decided by the gateway).
            let body = AccountBody::Fill {
                t0: FillT0 {
                    symbol: fill.symbol.clone(),
                    side: side(fill.side),
                    verb,
                    algo: None,
                    fill_key: crate::host_notify::fill_key(&self.notify.scope, &symbol, &key_id),
                    placed_here,
                },
                t1: T1::Present(FillT1 {
                    quantity,
                    average_price: fill.average_price(),
                    fee: None,
                    realized_pnl: None,
                }),
            };
            self.notify.emit(Draft {
                collapse: Some(crate::host_notify::opaque_key(
                    &self.notify.scope.account_digest,
                    &format!("{symbol}\0{key_id}"),
                )),
                occurred_at: fill.occurred_at,
                push: fill
                    .tokens
                    .take()
                    .filter(|tokens| !tokens.is_empty())
                    .map(|fill_tokens| FillPush { fill_tokens }),
                ..Draft::new(body, natural_key, Source::Venue)
            });
        }
    }

    /// AGT-196: whether this account placed the order on `symbol`, by its id
    /// (which covers a triggered child its algo linked), its native id on a
    /// client-keyed venue (`key_id`), client order id or parent. False is "not
    /// known here", never "foreign".
    fn placed_here(
        &self,
        symbol: &str,
        order_id: &str,
        key_id: &str,
        identities: &Identities,
        loose: bool,
    ) -> bool {
        let placements = safe_cex_native::own_placements::lock(&self.placements);
        placements.placed(symbol, order_id)
            || placements.placed(symbol, key_id)
            || identities.0.iter().any(|id| placements.placed(symbol, id))
            // A fill without its own fill id cannot say which order under its
            // client id it is: claimed if any could be ours (a duplicate push,
            // never a withheld one).
            || (loose && placements.claims_any_native_of(symbol, order_id))
    }

    /// A server-initiated placement the venue refused outright.
    fn rejected(
        &self,
        algo: AlgoType,
        symbol: &str,
        order_side: OrderSide,
        amounts: (f64, Option<f64>),
    ) {
        if self.ended.get() || !self.delegated() {
            return;
        }
        // A chase placement on a market whose live chases are all TWAP slices is the TWAP's.
        let algo = if algo == AlgoType::Chase {
            let matching: Vec<_> = self
                .active_chases()
                .into_iter()
                .filter(|chase| chase.symbol == symbol && chase.side == order_side)
                .collect();
            if !matching.is_empty() && matching.iter().all(|chase| chase.twap_id.is_some()) {
                AlgoType::Twap
            } else {
                AlgoType::Chase
            }
        } else {
            algo
        };
        let now = Instant::now();
        let key = (
            algo_name(algo),
            symbol.to_owned(),
            order_side == OrderSide::Buy,
        );
        {
            let mut rejected = self.rejected.borrow_mut();
            rejected.retain(|_, at| now.duration_since(*at) < REJECT_REPEAT);
            if rejected.contains_key(&key) {
                return;
            }
            rejected.insert(key, now);
        }
        let (amount, price) = amounts;
        let body = AccountBody::OrderRejected {
            t0: OrderRejectedT0 {
                symbol: symbol.to_owned(),
                side: side(order_side),
                reason: "venueRejected".into(),
                algo: Some(algo),
            },
            t1: T1::Present(OrderT1 {
                quantity: (amount.is_finite() && amount > 0.0).then_some(amount),
                price: price.filter(|price| price.is_finite() && *price > 0.0),
                trigger: None,
            }),
        };
        let natural_key = format!(
            "{}\0{symbol}\0{:?}\0{}",
            algo_name(algo),
            order_side,
            self.notify.now_ms()
        );
        self.notify
            .emit(Draft::new(body, natural_key, Source::Algo));
    }

    /// Sees every algo reply before it reaches the page.
    pub(crate) fn observe(&self, op: &str, data: &str) {
        match op {
            "chaser:complete" => self.chase_ended(data),
            "twap:stateUpdate" => self.twaps_changed(data),
            "grid:stateUpdate" => self.grids_changed(data),
            "grid:complete" => self.grid_ended(data),
            "error" => self.twap_error(data),
            _ => {}
        }
    }

    fn chase_ended(&self, data: &str) {
        let Ok(end) = serde_json::from_str::<Value>(data) else {
            return;
        };
        let (Some(id), Some(symbol), Some(reason)) = (
            end["id"].as_str(),
            end["symbol"].as_str(),
            end["stopReason"].as_str(),
        ) else {
            return;
        };
        let reason = base_reason(reason);
        if self.ended.get()
            || CLIENT_CHASE_STOPS.contains(&reason)
            || self
                .active_chases()
                .iter()
                .any(|chase| chase.id == id && chase.twap_id.is_some())
            || !self.delegated()
        {
            return;
        }
        let how = if FINISHED_CHASE_STOPS.contains(&reason) {
            End::Finished
        } else {
            End::Errored
        };
        self.algo_stopped(AlgoType::Chase, id, symbol, side_of(&end["side"]), how);
    }

    /// A grid pauses by itself and can run again, so each pause the user did not ask for is
    /// told, not only its end.
    fn grids_changed(&self, data: &str) {
        let Ok(data) = serde_json::from_str::<Value>(data) else {
            return;
        };
        for row in data["grids"].as_array().into_iter().flatten() {
            let Some(id) = row["id"].as_str() else {
                continue;
            };
            let paused = row["status"] == "paused";
            let was = self.grids.borrow_mut().insert(id.to_owned(), paused);
            // One first seen paused was restored so.
            if paused && was == Some(false) {
                self.grid_stopped(row);
            }
        }
    }

    fn grid_ended(&self, data: &str) {
        let Ok(row) = serde_json::from_str::<Value>(data) else {
            return;
        };
        if let Some(id) = row["id"].as_str() {
            self.grids.borrow_mut().remove(id);
        }
        self.grid_stopped(&row);
    }

    fn grid_stopped(&self, row: &Value) {
        let (Some(id), Some(symbol)) = (row["id"].as_str(), row["symbol"].as_str()) else {
            return;
        };
        let Some(end) = grid_end(row["reason"].as_str().unwrap_or_default()) else {
            return;
        };
        if self.ended.get() || !self.delegated() {
            return;
        }
        let side = match row["side"].as_str() {
            Some("long") => Some(Side::Buy),
            Some("short") => Some(Side::Sell),
            _ => None,
        };
        self.algo_stopped(AlgoType::Grid, id, symbol, side, end);
    }

    /// The account is going, whatever the cause: one `algo.stopped` per grid still trading.
    /// `None` is a failed algo feed. It reports after the Tap ended, as `server_stopped` does.
    pub(crate) fn grids_stopped(&self, grids: &[GridJob], reason: Option<StopReason>) {
        if !self.delegated() {
            return;
        }
        let end = reason.map_or(Some(End::FeedFailed), |reason| grid_end(reason.as_str()));
        let Some(end) = end else { return };
        for grid in grids.iter().filter(|grid| !grid.paused) {
            let side = Some(grid_side(grid.side));
            self.algo_stopped(AlgoType::Grid, &grid.id, &grid.symbol, side, end);
        }
    }

    /// One `algo.stopped`, keyed per algo end. A TWAP stopped by a box stop or
    /// a failed feed gets an id minted once per stop (§6.4): the TWAP is
    /// restored under its id, and sharing the key would make the gateway drop
    /// its later real end as a duplicate (it keys rows by id).
    fn algo_stopped(&self, algo: AlgoType, id: &str, symbol: &str, side: Option<Side>, end: End) {
        let name = algo_name(algo);
        let natural_key = match (algo, end) {
            // It can pause any number of times.
            (AlgoType::Grid, _) => format!("{name}\0{id}\0{}", self.notify.now_ms()),
            (AlgoType::Twap, End::ServerStopped) => {
                format!("{name}\0{id}\0serverRestart\0{}", self.notify.now_ms())
            }
            (AlgoType::Twap, End::FeedFailed) => {
                format!("{name}\0{id}\0feedFailed\0{}", self.notify.now_ms())
            }
            _ => format!("{name}\0{id}"),
        };
        self.notify.emit(Draft {
            collapse: Some(crate::host_notify::opaque_key(
                &self.notify.scope.account_digest,
                &format!("{name}:{id}"),
            )),
            job: Some(id.to_owned()),
            ..Draft::new(stopped(algo, symbol, side, end), natural_key, Source::Algo)
        });
    }

    /// The running jobs changed (or the resident is new): an `epoch` list.
    /// Nothing once the Tap ended: a stop sends its own end.
    pub(crate) fn list(&self, jobs: Vec<EpochJob>) {
        if self.ended.get() || !self.delegated() {
            return;
        }
        self.notify.list(jobs);
    }

    /// The epoch's end, after the stop's final flush, with the list the host
    /// read where it took the stop (§7).
    pub(crate) fn epoch_end(&self, end: EpochEnd, jobs: Vec<EpochJob>) {
        self.notify.end(end, jobs);
    }

    /// A box stop (drain, SIGTERM, forced user drain): one `serverRestart` stop per
    /// chase and TWAP still running, as chases are never restored. Stopping chases,
    /// slices, paused TWAPs and TWAPs with a client stop in flight are skipped.
    pub(crate) fn server_stopped(&self, chases: &[safe_cex_chaser::ActiveChaser], twaps: &[Value]) {
        self.cut_short(chases, twaps, End::ServerStopped);
    }

    /// A failed algo feed ends the algos and leaves the account running: one
    /// `algo.stopped {error}` per listed job, then the emptied list (§7). It
    /// reports after the Tap ended, as `server_stopped` does.
    pub(crate) fn feed_failed(&self, chases: &[safe_cex_chaser::ActiveChaser], twaps: &[Value]) {
        if !self.delegated() {
            return;
        }
        self.cut_short(chases, twaps, End::FeedFailed);
        self.notify.list(Vec::new());
    }

    fn cut_short(&self, chases: &[safe_cex_chaser::ActiveChaser], twaps: &[Value], end: End) {
        if !self.delegated() {
            return;
        }
        for chase in chases
            .iter()
            .filter(|chase| !chase.is_stopped && chase.twap_id.is_none())
        {
            self.algo_stopped(
                AlgoType::Chase,
                &chase.id,
                &chase.symbol,
                Some(side(chase.side)),
                end,
            );
        }
        let client_stopped = self.client_stopped.borrow();
        for twap in twaps {
            let Some(id) = twap["id"].as_str() else {
                continue;
            };
            if twap["status"] == "paused" || client_stopped.contains(id) {
                continue;
            }
            self.algo_stopped(
                AlgoType::Twap,
                id,
                twap["activeMarket"]["symbol"].as_str().unwrap_or_default(),
                side_of(&twap["side"]),
                end,
            );
        }
    }

    /// TWAP's slice-failure and shortfall reports (`report` in the TWAP factory)
    /// begin `TWAP <symbol> `; its end is then an error, not a finish. An owner
    /// rebind reports `TWAPs stopped: ...` and empties the map: all errored.
    fn twap_error(&self, data: &str) {
        let text = serde_json::from_str::<String>(data).unwrap_or_else(|_| data.to_owned());
        if text.starts_with("TWAPs ") {
            for seen in self.twaps.borrow_mut().values_mut() {
                seen.errored = true;
            }
            return;
        }
        let Some(rest) = text.strip_prefix("TWAP ") else {
            return;
        };
        for seen in self.twaps.borrow_mut().values_mut() {
            if rest
                .strip_prefix(seen.symbol.as_str())
                .is_some_and(|after| after.starts_with(' '))
            {
                seen.errored = true;
            }
        }
    }

    /// A completed TWAP leaves the state map; it is never shown as completed.
    fn twaps_changed(&self, data: &str) {
        let Ok(Value::Object(rows)) = serde_json::from_str::<Value>(data) else {
            return;
        };
        let mut twaps = self.twaps.borrow_mut();
        for (id, row) in &rows {
            let options = &row["options"];
            twaps.entry(id.clone()).or_insert_with(|| TwapSeen {
                symbol: options["activeMarket"]["symbol"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                side: side_of(&options["side"]),
                errored: false,
            });
        }
        let gone: Vec<_> = twaps
            .keys()
            .filter(|id| !rows.contains_key(*id))
            .cloned()
            .collect();
        let mut ended = Vec::new();
        for id in gone {
            if let Some(seen) = twaps.remove(&id) {
                let client = self.client_stopped.borrow_mut().remove(&id);
                if !client {
                    ended.push((id, seen));
                }
            }
        }
        drop(twaps);
        if self.ended.get() || ended.is_empty() || !self.delegated() {
            return;
        }
        for (id, seen) in ended {
            let end = if seen.errored {
                End::Errored
            } else {
                End::Finished
            };
            self.algo_stopped(AlgoType::Twap, &id, &seen.symbol, seen.side, end);
        }
    }
}

/// Chase and TWAP contexts: placements they send are server-initiated, so a
/// venue refusal becomes `order.rejected`. Exec and nuke use the untapped port.
pub(crate) struct RejectTap<P> {
    pub port: Rc<P>,
    pub tap: Rc<Tap>,
    pub algo: AlgoType,
}

/// A placement's first leg (symbol, side, amount and price), which a venue
/// rejection is reported against.
type PlacementTarget = (String, OrderSide, (f64, Option<f64>));

fn placement_target(command: &Command) -> Option<PlacementTarget> {
    match command {
        Command::PlaceOrders { orders, .. } => orders.first().map(|order| {
            (
                order.symbol.clone(),
                order.side,
                (order.amount, order.price),
            )
        }),
        _ => None,
    }
}

impl<P: AccountPort + 'static> RejectTap<P> {
    /// `result`, reporting a venue rejection of the placement it answers.
    fn tap_rejection(
        &self,
        target: Option<PlacementTarget>,
        result: CommandFuture,
    ) -> CommandFuture {
        let Some((symbol, order_side, amounts)) = target else {
            return result;
        };
        let (tap, algo) = (self.tap.clone(), self.algo);
        Box::pin(async move {
            let result = result.await;
            if let Err(error) = &result
                && error.outcome == Some(Outcome::Rejected)
            {
                tap.rejected(algo, &symbol, order_side, amounts);
            }
            result
        })
    }
}

impl<P: AccountPort + 'static> AccountPort for RejectTap<P> {
    fn store(&self) -> Ref<'_, AlgoStore> {
        self.port.store()
    }
    fn subscribe(&self) -> tokio::sync::mpsc::UnboundedReceiver<Change> {
        self.port.subscribe()
    }
    fn next_command_id(&self) -> CommandId {
        self.port.next_command_id()
    }
    fn manages(&self, command: &Command) {
        self.port.manages(command)
    }
    fn command(&self, command: Command) -> CommandFuture {
        let target = placement_target(&command);
        self.tap_rejection(target, self.port.command(command))
    }
    fn place(&self, command: Command) -> CommandFuture {
        let target = placement_target(&command);
        self.tap_rejection(target, self.port.place(command))
    }
    fn fences_commands(&self) -> bool {
        self.port.fences_commands()
    }
    fn command_with_authority(
        &self,
        command: Command,
        authority: safe_cex_engine::CommandAuthority,
    ) -> CommandFuture {
        let target = placement_target(&command);
        self.tap_rejection(target, self.port.command_with_authority(command, authority))
    }
    fn cancel_own_orders(
        &self,
        command: Command,
        reduces: Option<&str>,
        sent: Option<safe_cex_algos::Sent>,
    ) -> CommandFuture {
        self.port.cancel_own_orders(command, reduces, sent)
    }
    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        self.port.capabilities()
    }
    fn emit(&self, op: &str, data: String) {
        self.port.emit(op, data);
    }
}

#[cfg(test)]
#[path = "algo_notify_tests.rs"]
mod tests;
