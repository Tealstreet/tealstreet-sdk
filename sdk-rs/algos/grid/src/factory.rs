//! Runs one account's grids on the shared algo runtime: `grid:*` ops arrive through
//! [`AlgoFactory`], and the book's effects become engine commands and wire replies.

use std::cell::{Cell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::hash::{BuildHasher, RandomState};
use std::rc::Rc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Arc;
use std::task::Poll;

#[cfg(not(target_arch = "wasm32"))]
use safe_cex_algos::Sent;
use safe_cex_algos::{AlgoCx, AlgoFactory, Change, executor};
use safe_cex_engine::engine::{Command, Query, VenueAction};
use safe_cex_engine::error::{Outcome, VenueError};
use safe_cex_engine::model::{CancelOrderRef, Order, OrderSide, OrderType, PositionSide};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Notify;

pub mod ended;

use crate::answer::{self, Content};
use crate::book::{
    Allowance, Effect, GridBook, Key, OnDuration, OpenStop, RESTORE_STOPS_MS, Saved, Settings, View,
};
use crate::outcome::{CancelOutcome, StopReason};
use crate::pack::{UNPACKED_MAX, pack, unpack};
use crate::plan::{GridParams, GridPlan, GridSide, PlanContext, Quote, Spacing, Terms, plan};

pub const CLIENT_ID_MARKER: &str = safe_cex_engine::client_order_id::GRID_MARKER;
/// How long a cancel has to answer once it has left the server (contract, section 5). It can wait
/// behind other writes first: on Hyperliquid the cancels of 50 levels take about 17 s to leave.
pub const CANCEL_ANSWER_MS: u64 = 8_000;
/// How long anything else has to answer before it counts as unknown. The engine's own wait
/// only refuses a command that starts late: nothing ends one that is already on its way.
/// Longer than that wait, so a slow answer is still used.
pub const ANSWER_MS: u64 = safe_cex_engine::DEFAULT_COMMAND_WAIT_MS as u64 + 10_000;
/// How long after the exchange refused a write because the account was out of requests its stops go
/// without an expiry. How many are left is not known before that (`userRateLimit` is never read).
#[cfg(not(target_arch = "wasm32"))]
const REQUESTS_BACK_MS: f64 = 3_600_000.0;
/// How often a shutdown looks whether its cancels are answered.
const SETTLE_POLL_MS: u64 = 25;
/// How many ended grids are remembered. A client can name any ID, so there is a limit.
/// Twice what the router keeps, so that its whole list fits beside new ones.
const ENDED_KEPT: usize = 2_000;
/// The only venue whose attached stops are proven (contract, section 12).
const VENUE: &str = "hyperliquid";

/// How the refusal of a restore starts when other grids of the same message may have been taken
/// up. Any other refusal of one means that nothing happened.
pub const SOME_REFUSED: &str = "Some grids couldn’t be restored";

pub const GRID_OPS: &[&str] = &[
    "grid:plan",
    "grid:state",
    "grid:start",
    "grid:update",
    "grid:pause",
    "grid:resume",
    "grid:stop",
];

/// What only the host knows about the account.
pub trait GridHost {
    /// Fees (a builder fee included), margin and maintenance for a grid on `symbol` now.
    fn context(&self, symbol: &str) -> Result<PlanContext, String>;
    /// Fees and market rules alone, which a restored grid needs before its margin is known.
    fn terms(&self, symbol: &str) -> Result<Terms, String> {
        self.context(symbol).map(|context| context.terms())
    }
    /// Why no grid may start on `symbol`: another algo is opening there, or a kill switch.
    fn refuses_start(&self, symbol: &str) -> Option<String> {
        let _ = symbol;
        None
    }
}

#[derive(Clone)]
pub struct GridFactory(Rc<Inner>);

struct Inner {
    /// The account's context, never a socket's: a grid outlives the client that started it.
    cx: AlgoCx,
    host: Rc<dyn GridHost>,
    grids: RefCell<Vec<GridBook>>,
    /// Grids that ended while one of their stops may still be there. They only cancel that one, so
    /// they hold up neither a new grid on the market nor a shutdown (lead, 2026-12-31).
    leaving: RefCell<Vec<GridBook>>,
    /// Order IDs last seen in the store, to notice one that left it.
    listed: RefCell<HashSet<String>>,
    /// The last state sent, without the PnL that moves with every price.
    published: RefCell<Value>,
    woken: Notify,
    started: Cell<bool>,
    seed: RandomState,
    minted: Cell<u64>,
    /// Shared by the account's grids, as the server's limit is.
    writes: Allowance,
    /// The server is letting the account go: nothing new may start.
    closing: Cell<bool>,
    /// Another server may trade for this account by now, so nothing more is sent.
    frozen: Cell<bool>,
    /// Newer copies of grids that run here, until those know what became of their levels.
    newer: RefCell<Vec<Newer>>,
    /// The IDs of grids that ended, here or on another device, so that an older copy can't bring
    /// one back. The oldest go first. Lost when the server restarts.
    ended: RefCell<VecDeque<String>>,
    /// The router keeps that list too ([`ended`]). Off: everything ends with this server.
    lists: Cell<bool>,
    /// The router's list is here.
    known: Cell<bool>,
    /// Copies saved by then are refused: the router has forgotten grids that ended before.
    refuse_until: Cell<f64>,
    records: RefCell<Vec<ended::Record>>,
    /// Copies that wait for the list.
    held: RefCell<Vec<Restore>>,
    told_late: Cell<bool>,
    reports: Notify,
    epochs: Cell<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Range {
    side: String,
    lower: f64,
    upper: f64,
    levels: u32,
    spacing: String,
    size: f64,
    max_loss: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Start {
    id: String,
    symbol: String,
    #[serde(flatten)]
    range: Range,
    #[serde(default)]
    reanchor: bool,
    #[serde(default)]
    on_duration: Option<String>,
    #[serde(default)]
    duration_ms: Option<f64>,
    /// The plan the user confirmed, as [`plan_json`] writes it.
    plan: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Update {
    id: String,
    #[serde(default)]
    reanchor: Option<bool>,
    #[serde(default)]
    on_duration: Option<String>,
    /// Absent leaves it; null removes it.
    #[serde(default, deserialize_with = "present")]
    duration_ms: Option<Option<f64>>,
    #[serde(default)]
    range: Option<Range>,
    #[serde(default)]
    plan: Option<Value>,
}

/// Places nothing. The answer is a `grid:plan` event with the same `requestId`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Ask {
    request_id: String,
    symbol: String,
    #[serde(flatten)]
    range: Range,
}

/// A grid's last state frame, of which only this much is read.
#[derive(Deserialize)]
struct Restore<S = Option<Saved>> {
    id: String,
    symbol: String,
    status: String,
    /// `None` for one that can't be read.
    saved: S,
}

#[derive(Deserialize)]
struct Target {
    id: String,
    /// Only `grid:stop` reads it. The position is kept unless the user chose otherwise.
    #[serde(default)]
    close: bool,
}

fn present<'de, D: serde::Deserializer<'de>>(value: D) -> Result<Option<Option<f64>>, D::Error> {
    Option::<f64>::deserialize(value).map(Some)
}

impl Range {
    fn params(&self) -> Result<GridParams, String> {
        Ok(GridParams {
            side: match self.side.as_str() {
                "long" => GridSide::Long,
                "short" => GridSide::Short,
                other => return Err(format!("Unknown grid side {other}")),
            },
            lower: self.lower,
            upper: self.upper,
            levels: self.levels,
            spacing: match self.spacing.as_str() {
                "arithmetic" => Spacing::Arithmetic,
                "geometric" => Spacing::Geometric,
                other => return Err(format!("Unknown grid spacing {other}")),
            },
            size: self.size,
            max_loss: self.max_loss,
        })
    }
}

fn on_duration(value: &str) -> Result<OnDuration, String> {
    match value {
        "keep" => Ok(OnDuration::Keep),
        "close" => Ok(OnDuration::Close),
        other => Err(format!("Unknown grid ending {other}")),
    }
}

fn valid_duration(value: Option<f64>) -> Result<Option<f64>, String> {
    match value {
        Some(ms) if !(ms.is_finite() && ms > 0.0) => {
            Err("The grid’s duration must be longer than zero".into())
        }
        value => Ok(value),
    }
}

/// The orders a plan would place: what the user confirms, and what a start is held to.
pub fn plan_json(plan: &GridPlan) -> Value {
    json!({
        "levels": plan.levels.iter()
            .map(|level| json!({"open": level.open, "close": level.close}))
            .collect::<Vec<_>>(),
        "levelSize": plan.level_size,
        "notional": plan.notional,
        "stopPrice": plan.stop_price,
        "liquidationPrice": plan.liquidation_price,
    })
}

/// [`GridPlan::same_orders`] for a plan that came back over the wire. It is read into numbers
/// first: JavaScript sends our `800.0` back as `800`, and as JSON values those differ.
fn confirmed(ours: &GridPlan, theirs: &Value) -> bool {
    #[derive(Deserialize)]
    struct Level {
        open: f64,
        close: f64,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Theirs {
        levels: Vec<Level>,
        level_size: f64,
        stop_price: f64,
    }
    Theirs::deserialize(theirs).is_ok_and(|theirs| {
        let levels = theirs.levels.iter().map(|level| (level.open, level.close));
        levels.eq(ours.levels.iter().map(|level| (level.open, level.close)))
            && theirs.level_size == ours.level_size
            && theirs.stop_price == ours.stop_price
    })
}

impl GridFactory {
    pub fn new(account_cx: AlgoCx, host: Rc<dyn GridHost>) -> Self {
        Self(Rc::new(Inner {
            cx: account_cx,
            host,
            grids: RefCell::default(),
            leaving: RefCell::default(),
            listed: RefCell::default(),
            published: RefCell::default(),
            woken: Notify::new(),
            started: Cell::new(false),
            seed: RandomState::new(),
            minted: Cell::new(0),
            writes: Allowance::default(),
            closing: Cell::new(false),
            frozen: Cell::new(false),
            newer: RefCell::default(),
            ended: RefCell::default(),
            lists: Cell::new(false),
            known: Cell::new(false),
            refuse_until: Cell::new(0.0),
            records: RefCell::default(),
            held: RefCell::default(),
            told_late: Cell::new(false),
            reports: Notify::new(),
            epochs: Cell::new(0),
        }))
    }

    /// Every grid's state frame, for the account's store, with what a restore needs.
    pub fn active_grids(&self) -> Vec<Value> {
        let grids = self.0.grids.borrow();
        let frame = |grid: &GridBook| {
            let mut state = self.0.state(grid);
            state["saved"] = pack(&grid.saved(self.0.cx.now_ms()));
            state
        };
        grids.iter().map(frame).chain(self.0.unstored()).collect()
    }

    /// Cancels every grid's levels before the account goes, all at once. Positions and their
    /// stops stay, and nothing can start afterwards. Returns whether all of it was confirmed
    /// within [`CANCEL_ANSWER_MS`].
    pub async fn shutdown(&self, reason: StopReason) -> bool {
        self.0.closing.set(true);
        self.pause_each(|grid, view| grid.leave(reason, view));
        self.0.settled().await
    }

    /// Refuses the grids a client brought back that the account no longer allows, once for each.
    /// The host calls it when it knows their markets' leverage; a resume checks again.
    pub fn check_restored(&self) {
        self.0.advance_with(|grid, view| {
            if !grid.is_checked()
                && let Ok(context) = (view.context)()
            {
                let _ = grid.allowed(&context);
            }
        });
    }

    /// Pauses every running grid and cancels its levels. Unlike a shutdown, they may resume.
    pub fn pause_all(&self, reason: StopReason) {
        self.pause_each(|grid, view| grid.suspend(reason, view));
    }

    fn pause_each(&self, pause: impl Fn(&mut GridBook, &View<'_>) -> Vec<Effect>) {
        for id in self.0.ids() {
            let effects = self.0.with(&id, &pause);
            self.0.run(&id, effects.unwrap_or_default());
        }
        self.0.publish();
        self.0.woken.notify_one();
    }

    /// The server may not trade for this account any more: every grid is shown as paused, and
    /// nothing is cancelled.
    pub fn freeze(&self, reason: StopReason) {
        self.0.closing.set(true);
        self.0.frozen.set(true);
        for grid in self.0.grids.borrow_mut().iter_mut() {
            grid.freeze(reason);
        }
        self.0.publish();
    }

    /// Every grid here, for what the host counts and announces.
    pub fn jobs(&self) -> Vec<GridJob> {
        let grids = self.0.grids.borrow();
        let job = |grid: &GridBook| GridJob {
            id: grid.id.clone(),
            symbol: grid.symbol.clone(),
            side: grid.side(),
            paused: grid.is_paused(),
            settling: grid.is_settling(),
        };
        grids.iter().map(job).collect()
    }

    /// The symbol and ID of each order that can still trade. `None` was never named.
    pub fn resting(&self) -> Vec<(String, Option<String>)> {
        let grids = self.0.grids.borrow();
        let named = |grid: &GridBook| {
            let symbol = grid.symbol.clone();
            let ids = grid.resting_ids().into_iter();
            ids.map(move |id| (symbol.clone(), id)).collect::<Vec<_>>()
        };
        grids.iter().flat_map(named).collect()
    }

    /// A nuke's first step: ends every grid and waits for its levels to go. The nuke itself
    /// cancels the stops and closes the position.
    pub async fn stop_for_nuke(&self) -> NukeStop {
        let stopped = self.0.ids();
        let symbols: Vec<(String, String)> = stopped
            .iter()
            .filter_map(|id| Some((id.clone(), self.0.find(id).ok()?)))
            .collect();
        for id in &stopped {
            // An `Err` is a grid that has just ended.
            let _ = self.0.control(id, |grid, view| grid.stop(false, view));
        }
        self.0.settled().await;
        let grids = self.0.grids.borrow();
        let left = symbols.into_iter().flat_map(|(id, symbol)| {
            let grid = grids.iter().find(|grid| grid.id == id);
            let resting = grid.map(GridBook::resting_ids).unwrap_or_default();
            resting.into_iter().map(move |id| (symbol.clone(), id))
        });
        NukeStop {
            left: left.collect(),
            stopped,
        }
    }
}

/// One grid, as the host counts it.
#[derive(Clone, Debug, PartialEq)]
pub struct GridJob {
    pub id: String,
    pub symbol: String,
    pub side: GridSide,
    pub paused: bool,
    /// It waits for an order that can still trade.
    pub settling: bool,
}

/// What [`GridFactory::stop_for_nuke`] did.
#[derive(Clone, Debug, PartialEq)]
pub struct NukeStop {
    /// The grids it ended.
    pub stopped: Vec<String>,
    /// The symbol and ID of each order that may still trade. `None` was never named.
    pub left: Vec<(String, Option<String>)>,
}

impl AlgoFactory for GridFactory {
    fn ops(&self) -> &'static [&'static str] {
        GRID_OPS
    }

    fn handle(&self, op: &str, data: &str, _op_cx: &AlgoCx) -> Result<(), String> {
        fn parse<'a, T: Deserialize<'a>>(op: &str, data: &'a str) -> Result<T, String> {
            serde_json::from_str(data).map_err(|error| format!("{op}: {error}"))
        }
        let inner = &self.0;
        if inner.cx.scope.is_disposed() {
            return Err("The account is stopping".into());
        }
        if inner.closing.get() && matches!(op, "grid:start" | "grid:resume" | "grid:state") {
            return Err("The server is restarting. Try again in a moment.".into());
        }
        match op {
            "grid:plan" => inner.ask(parse(op, data)?),
            "grid:state" => {
                let packed: Vec<Restore<Value>> = parse(op, data)?;
                let mut left = UNPACKED_MAX;
                let mut rows = Vec::with_capacity(packed.len());
                for row in packed {
                    let saved = unpack(&row.saved, &mut left).map_err(|_| {
                        "Your saved grids are too large to restore together. Restore them one at a time"
                    })?;
                    rows.push(Restore {
                        // The device chose this copy by the revision it could read. One that
                        // can't be read is refused by itself, as [`GridBook::restore`] says.
                        saved: saved
                            .filter(|saved: &Saved| row.saved["revision"] == saved.revision),
                        id: row.id,
                        symbol: row.symbol,
                        status: row.status,
                    });
                }
                if inner.lists.get() && !inner.known.get() {
                    return inner.hold(rows);
                }
                inner.restore(rows)
            }
            "grid:start" => inner.start(parse(op, data)?),
            "grid:update" => inner.update(parse(op, data)?),
            "grid:pause" => inner.control(&parse::<Target>(op, data)?.id, GridBook::pause),
            "grid:resume" => {
                let id = parse::<Target>(op, data)?.id;
                if inner.lists.get() && !inner.known.get() {
                    return Err(ended::STILL_CHECKING.into());
                }
                inner.not_being_replaced(&id)?;
                let symbol = inner.find(&id)?;
                if let Some(reason) = inner.host.refuses_start(&symbol) {
                    return Err(reason);
                }
                for grid in inner.grids.borrow_mut().iter_mut() {
                    if grid.id == id && grid.is_from_copy() {
                        inner.orders_known()?;
                        inner.refuse_if_older(grid);
                    }
                }
                inner.control(&id, GridBook::resume)
            }
            "grid:stop" => {
                let Target { id, close } = parse(op, data)?;
                inner.control(&id, |grid, view| grid.stop(close, view))
            }
            _ => Err(format!("Unknown grid op {op}")),
        }
    }
}

struct Newer {
    row: Restore,
    /// When the trader hears that it still waits.
    tell_at: Option<f64>,
}

fn open_stop(order: &Order) -> OpenStop {
    OpenStop {
        id: order.id.clone(),
        client_id: order.client_order_id.clone(),
        side: order.side,
        price: order.price,
        // Hyperliquid gives one for the whole position no size.
        size: match order.amount > 0.0 {
            true => order.remaining,
            false => f64::INFINITY,
        },
    }
}

fn is_newer(row: &Restore, grid: &GridBook) -> bool {
    let saved = row.saved.as_ref();
    saved.is_some_and(|saved| saved.revision > grid.revision())
}

fn is_newer_row(row: &Restore, other: &Restore) -> bool {
    let revision = |row: &Restore| row.saved.as_ref().map(|saved| saved.revision);
    revision(row) > revision(other)
}

/// What `answer` says within [`CANCEL_ANSWER_MS`] of the write leaving. One that never leaves is
/// refused by the engine itself, or given up after [`ANSWER_MS`].
async fn answered_once_sent<T>(
    answer: impl Future<Output = T>,
    left: &Notify,
) -> Result<T, executor::Elapsed> {
    let mut answer = std::pin::pin!(answer);
    let mut leaving = std::pin::pin!(left.notified());
    let waiting = std::future::poll_fn(|cx| {
        if let Poll::Ready(result) = answer.as_mut().poll(cx) {
            return Poll::Ready(Some(result));
        }
        leaving.as_mut().poll(cx).map(|()| None)
    });
    match executor::timeout(ANSWER_MS, waiting).await? {
        Some(result) => Ok(result),
        None => executor::timeout(CANCEL_ANSWER_MS, answer).await,
    }
}

/// The levels these effects cancel. They go in one command: a server that is stopping has 8 seconds
/// for all of them, and on Hyperliquid the commands leave 334 ms apart (lead, 2026-12-31).
fn levels_to_cancel(effects: &[Effect]) -> Vec<(Key, String)> {
    let level = |effect: &Effect| match effect {
        Effect::Cancel {
            key,
            id,
            reduces: false,
        } => Some((*key, id.clone())),
        _ => None,
    };
    effects.iter().filter_map(level).collect()
}

impl Inner {
    fn find(&self, id: &str) -> Result<String, String> {
        let grids = self.grids.borrow();
        grids
            .iter()
            .find(|grid| grid.id == id)
            .map(|grid| grid.symbol.clone())
            .ok_or_else(|| "The grid isn’t running".to_owned())
    }

    /// The market of a grid that runs, or that ended with a missing stop.
    fn symbol_of(&self, id: &str) -> Option<String> {
        let symbol = |grids: &RefCell<Vec<GridBook>>| {
            let grids = grids.borrow();
            let grid = grids.iter().find(|grid| grid.id == id);
            grid.map(|grid| grid.symbol.clone())
        };
        symbol(&self.grids).or_else(|| symbol(&self.leaving))
    }

    /// Until nothing the grids sent can still trade or is waited for, or the time is up.
    async fn settled(&self) -> bool {
        let deadline = self.cx.now_ms() + CANCEL_ANSWER_MS as f64;
        loop {
            // The answer to the cancel of an ended grid's stop is the last chance to prove its end.
            let missing = self.leaving.borrow().iter().any(GridBook::proves_missing);
            if !missing && !self.grids.borrow().iter().any(GridBook::is_settling) {
                let grids = self.grids.borrow();
                return grids.iter().all(|grid| grid.resting_ids().is_empty());
            }
            if self.cx.now_ms() >= deadline {
                return false;
            }
            executor::sleep_ms(SETTLE_POLL_MS).await;
        }
    }

    fn ask(&self, ask: Ask) -> Result<(), String> {
        let planned = ask.range.params().and_then(|params| {
            let context = self.host.context(&ask.symbol)?;
            plan(&params, &context).map_err(|refusal| refusal.to_string())
        });
        let answer = match planned {
            Ok(plan) => json!({"requestId": ask.request_id, "plan": plan_json(&plan)}),
            Err(error) => json!({"requestId": ask.request_id, "error": error}),
        };
        self.cx.port.emit("grid:plan", answer.to_string());
        Ok(())
    }

    /// Takes up grids another server let go. One that runs here already is left alone, unless
    /// it came from an older copy: then the newer one takes its place. A refused one is named and
    /// does not hold up the others.
    fn restore(self: &Rc<Self>, rows: Vec<Restore>) -> Result<(), String> {
        let mut refused = Vec::new();
        for row in rows {
            let mut newer = false;
            for grid in self.grids.borrow_mut().iter_mut() {
                // Another device had an older copy, and was here first.
                if grid.id != row.id {
                    continue;
                }
                if let Some(saved) = &row.saved {
                    grid.note_copy(self.copy_time(saved));
                }
                if row.status == "stopped" {
                    grid.refuse_stopped();
                } else {
                    newer |= grid.is_from_copy() && is_newer(&row, grid);
                }
            }
            if newer {
                let mut waiting = self.newer.borrow_mut();
                waiting.retain(|other| other.row.id != row.id || is_newer_row(&other.row, &row));
                if waiting.iter().all(|other| other.row.id != row.id) {
                    let tell_at = Some(self.cx.now_ms() + RESTORE_STOPS_MS);
                    waiting.push(Newer { row, tell_at });
                }
                continue;
            }
            if row.status == "stopped" {
                let known = self.ended.borrow().contains(&row.id);
                self.remember_ended(&row.id);
                if self.lists.get() && self.find(&row.id).is_err() {
                    if known {
                        // The device may forget its copy.
                        let state = json!({"id": row.id, "symbol": row.symbol, "status": "stopped", "reason": StopReason::User});
                        self.cx.port.emit("grid:complete", state.to_string());
                    } else {
                        self.record_stopped(&row);
                    }
                }
                continue;
            }
            if self.find(&row.id).is_ok() {
                continue;
            }
            let symbol = row.symbol.clone();
            if self.ended.borrow().contains(&row.id) {
                refused.push(format!("{symbol}: This grid has already ended"));
                continue;
            }
            if self.is_forgotten(row.saved.as_ref()) {
                refused.push(format!(
                    "{symbol}: This copy is too old to tell whether the grid has ended"
                ));
                continue;
            }
            if let Err(error) = self.restore_one(row) {
                refused.push(format!("{symbol}: {error}"));
            }
        }
        if !self.grids.borrow().is_empty() || !self.records.borrow().is_empty() {
            self.ensure_driver();
            self.advance(|_, _| {});
        }
        if refused.is_empty() {
            return Ok(());
        }
        Err(format!(
            "{SOME_REFUSED}, and their orders may still be open. Check your open orders. {}",
            refused.join(". ")
        ))
    }

    fn remember_ended(&self, id: &str) {
        let mut ended = self.ended.borrow_mut();
        if !ended.iter().any(|it| it == id) {
            ended.push_back(id.to_owned());
        }
        if ended.len() > ENDED_KEPT {
            ended.pop_front();
        }
    }

    /// Puts each newer copy in the place of the grid taken up from an older one, so that what
    /// only the newer one knows is protected (lead, 2026-12-29).
    fn take_newer(self: &Rc<Self>) {
        if self.newer.borrow().is_empty() || self.closing.get() {
            return;
        }
        let mut changed = Vec::new();
        let now = self.cx.now_ms();
        for Newer { row, tell_at } in self.newer.take() {
            let mut grids = self.grids.borrow_mut();
            let Some(old) = grids.iter_mut().find(|grid| grid.id == row.id) else {
                self.warn(&row.id, "The grid ended before a newer copy of it was read. That copy may have more orders open, so check your open orders and position");
                continue;
            };
            if !is_newer(&row, old) {
                continue;
            }
            // Its own levels may still turn out to rest, and the list may still be empty.
            if old.is_replaceable() && !(old.has_read_levels() && self.orders_known().is_ok()) {
                let late = tell_at.is_some_and(|at| now >= at);
                if late {
                    self.warn(&row.id, "A newer copy of this grid isn’t in use yet, as your orders are still being read. Until then, part of your position may have no stop");
                }
                let tell_at = tell_at.filter(|_| !late);
                self.newer.borrow_mut().push(Newer { row, tell_at });
                continue;
            }
            changed.push(row.id.clone());
            let new = if old.is_replaceable() {
                self.book(row).ok()
            } else {
                None
            };
            match new.and_then(|mut new| new.take_over(old, now).then_some(new)) {
                Some(mut new) => {
                    self.refuse_if_older(&mut new);
                    *old = new;
                }
                None => old.refuse_older(self.unknown_orders(&old.symbol, Some(old))),
            }
        }
        for id in changed {
            let effects = self.with(&id, |grid, view| grid.step(view));
            self.run(&id, effects.unwrap_or_default());
        }
    }

    fn warn(&self, id: &str, message: &str) {
        let data = json!({ "gridId": id, "message": message });
        self.cx.port.emit("warning", data.to_string());
    }

    fn not_being_replaced(&self, id: &str) -> Result<(), String> {
        if self.newer.borrow().iter().any(|newer| newer.row.id == id) {
            return Err("A newer copy of this grid is being read. Try again in a moment.".into());
        }
        Ok(())
    }

    fn book(&self, mut row: Restore) -> Result<GridBook, String> {
        if let Some(saved) = &mut row.saved {
            saved.saved_at = self.copy_time(saved);
        }
        let terms = self.host.terms(&row.symbol)?;
        let now = self.cx.now_ms();
        let mut grid =
            GridBook::restore(row.id, row.symbol, row.saved, terms, CLIENT_ID_MARKER, now)?;
        self.epochs.set(self.epochs.get() + 1);
        grid.epoch = self.epochs.get();
        Ok(grid)
    }

    fn restore_one(&self, row: Restore) -> Result<(), String> {
        {
            let store = self.cx.port.store();
            if store.venue != VENUE {
                return Err("Grids are only available on Hyperliquid".into());
            }
            if !store.markets.contains_key(&row.symbol) {
                return Err("the market isn’t available".into());
            }
        }
        if self
            .grids
            .borrow()
            .iter()
            .any(|grid| grid.symbol == row.symbol)
        {
            return Err("another grid is already on this market".into());
        }
        let mut grid = self.book(row)?;
        self.refuse_if_older(&mut grid);
        self.grids.borrow_mut().push(grid);
        Ok(())
    }

    /// An opening order of a grid's that the copy knows nothing of was sent after it was saved.
    fn refuse_if_older(&self, grid: &mut GridBook) {
        let unknown = self.unknown_orders(&grid.symbol, Some(grid));
        if unknown.is_some() {
            grid.refuse_older(unknown);
        }
    }

    /// Names every opening or closing order a grid left open on `symbol` that `grid` knows
    /// nothing of. A second closing order for a level could close more than it bought. Stops are
    /// left out: a grid that ended keeps them.
    fn unknown_orders(&self, symbol: &str, grid: Option<&GridBook>) -> Option<String> {
        let store = self.cx.port.store();
        let ours =
            |id: &str| id.starts_with(CLIENT_ID_MARKER) && !grid.is_some_and(|grid| grid.knows(id));
        let named: Vec<String> = store
            .orders
            .iter()
            .filter(|order| order.symbol == symbol)
            .filter(|order| !order.reduce_only || order.kind == OrderType::Limit)
            .filter(|order| order.client_order_id.as_deref().is_some_and(ours))
            .map(|order| {
                let side = match order.side {
                    OrderSide::Buy => "buy",
                    OrderSide::Sell => "sell",
                };
                let filled = match order.filled {
                    0.0 => String::new(),
                    filled if order.reduce_only => format!(" ({filled} filled)"),
                    filled => format!(" ({filled} filled, which may have no stop)"),
                };
                format!("{side} {} at {}{filled}", order.amount, order.price)
            })
            .collect();
        (!named.is_empty()).then(|| named.join(", "))
    }

    /// An order that isn't listed yet can't be told from one that isn't there.
    fn orders_known(&self) -> Result<(), String> {
        let loaded = self.cx.port.store().loaded;
        if loaded.is_some_and(|loaded| loaded.orders && !loaded.orders_stale) {
            return Ok(());
        }
        Err("Your orders are still loading. Try again in a moment.".into())
    }

    fn start(self: &Rc<Self>, start: Start) -> Result<(), String> {
        if self.lists.get() {
            if !self.known.get() {
                return Err(ended::STILL_CHECKING.into());
            }
            if !ended::valid_id(&start.id) {
                return Err("The grid’s ID isn’t valid".into());
            }
        }
        let params = start.range.params()?;
        let symbol = start.symbol;
        let duration_ms = valid_duration(start.duration_ms)?;
        let on_duration = start
            .on_duration
            .as_deref()
            .map_or(Ok(OnDuration::Keep), on_duration)?;
        {
            let store = self.cx.port.store();
            if store.venue != VENUE {
                return Err("Grids are only available on Hyperliquid".into());
            }
            if !store.markets.contains_key(&symbol) {
                return Err(format!("{symbol} isn’t available"));
            }
            if store.loaded.as_ref().is_none_or(|loaded| !loaded.positions) {
                return Err("Your positions are still loading. Try again in a moment.".into());
            }
            if store
                .positions
                .iter()
                .any(|position| position.symbol == symbol && position.contracts != 0.0)
            {
                return Err(format!(
                    "Close your {symbol} position first: a grid can’t tell it from its own"
                ));
            }
        }
        for grid in self.grids.borrow().iter() {
            if grid.id == start.id {
                return Err("This grid is already running".into());
            }
            if grid.symbol == symbol {
                return Err(format!("A grid is already running on {symbol}"));
            }
        }
        if self.ended.borrow().contains(&start.id) {
            return Err("This grid has already ended. Start a new one".into());
        }
        self.orders_known()?;
        if let Some(orders) = self.unknown_orders(&symbol, None) {
            return Err(format!(
                "An earlier grid still has orders open on {symbol}: {orders}. Cancel them first"
            ));
        }
        if let Some(reason) = self.host.refuses_start(&symbol) {
            return Err(reason);
        }
        let context = self.host.context(&symbol)?;
        let plan = plan(&params, &context).map_err(|refusal| refusal.to_string())?;
        if !confirmed(&plan, &start.plan) {
            return Err("The grid’s plan changed. Review it and start again.".into());
        }
        let settings = Settings {
            reanchor: start.reanchor,
            on_duration,
            duration_ms,
        };
        let now = self.cx.now_ms();
        let grid = GridBook::new(
            start.id,
            symbol,
            params,
            settings,
            context.terms(),
            plan,
            now,
        );
        self.grids.borrow_mut().push(grid);
        self.ensure_driver();
        self.advance(|_, _| {});
        Ok(())
    }

    fn update(self: &Rc<Self>, update: Update) -> Result<(), String> {
        let symbol = self.find(&update.id)?;
        self.not_being_replaced(&update.id)?;
        let (mut settings, side) = {
            let grids = self.grids.borrow();
            let grid = grids.iter().find(|grid| grid.id == update.id);
            let grid = grid.expect("found above");
            (grid.settings(), grid.side())
        };
        if let Some(reanchor) = update.reanchor {
            settings.reanchor = reanchor;
        }
        if let Some(ending) = &update.on_duration {
            settings.on_duration = on_duration(ending)?;
        }
        if let Some(duration) = update.duration_ms {
            settings.duration_ms = valid_duration(duration)?;
        }
        let replan = match update.range {
            None => None,
            Some(range) => {
                let params = range.params()?;
                if params.side != side {
                    return Err("A grid can’t change side. Start a new one.".into());
                }
                let context = self.host.context(&symbol)?;
                let plan = plan(&params, &context).map_err(|refusal| refusal.to_string())?;
                if !update.plan.is_some_and(|theirs| confirmed(&plan, &theirs)) {
                    return Err("The grid’s plan changed. Review it and try again.".into());
                }
                Some((params, context, plan))
            }
        };
        self.control(&update.id, |grid, view| grid.update(settings, replan, view))
    }

    fn control(
        self: &Rc<Self>,
        id: &str,
        act: impl FnOnce(&mut GridBook, &View<'_>) -> Result<Vec<Effect>, String>,
    ) -> Result<(), String> {
        self.find(id)?;
        let effects = self
            .with(id, act)
            .unwrap_or_else(|| Err("The grid isn’t running".to_owned()));
        // A refusal can change what the grid shows.
        self.publish();
        self.run(id, effects?);
        self.publish();
        self.woken.notify_one();
        Ok(())
    }

    /// Calls `act` on one grid with the account as it is now. No borrow outlives it.
    fn with<T>(&self, id: &str, act: impl FnOnce(&mut GridBook, &View<'_>) -> T) -> Option<T> {
        // Stops that go protect nothing. Only a grid that has ended asks.
        let going: HashSet<String> = match self.leaving.borrow().is_empty() {
            true => HashSet::new(),
            false => {
                let (grids, leaving) = (self.grids.borrow(), self.leaving.borrow());
                let all = grids.iter().chain(leaving.iter());
                all.flat_map(GridBook::cancelling)
                    .map(str::to_owned)
                    .collect()
            }
        };
        let mut grids = self.grids.borrow_mut();
        let mut leaving = self.leaving.borrow_mut();
        let mut all = grids.iter_mut().chain(leaving.iter_mut());
        let grid = all.find(|grid| grid.id == id)?;
        let symbol = grid.symbol.clone();
        let (quote, live) = {
            let store = self.cx.port.store();
            let tick = store
                .markets
                .get(&symbol)
                .map_or(0.0, |market| market.precision.price);
            // Without a watched book the venue reports no bid or ask, only a last price.
            let quote = store.tickers.get(&symbol).map(|ticker| Quote {
                bid: if ticker.bid > 0.0 {
                    ticker.bid
                } else {
                    ticker.last - tick
                },
                ask: if ticker.ask > 0.0 {
                    ticker.ask
                } else {
                    ticker.last
                },
                mark: ticker.mark,
            });
            let live: f64 = store
                .positions
                .iter()
                .filter(|position| position.symbol == symbol)
                .map(|position| match (position.side, grid.side()) {
                    (PositionSide::Long, GridSide::Long)
                    | (PositionSide::Short, GridSide::Short) => position.contracts,
                    _ => -position.contracts,
                })
                .sum();
            (quote, live)
        };
        let now = self.cx.now_ms();
        #[cfg(not(target_arch = "wasm32"))]
        let (exchange_now, exchange_said) = {
            let time = self.cx.port.store().exchange_time;
            let refused = |at| now - at < REQUESTS_BACK_MS;
            let spent = time.requests_refused_at.is_some_and(refused);
            let estimate = time.estimate(now).filter(|_| !spent);
            (estimate, time.at)
        };
        #[cfg(target_arch = "wasm32")]
        let (exchange_now, exchange_said) = (None, 0.0);
        let view = View {
            now,
            quote,
            live,
            live_known: self.cx.port.store().loaded.is_some_and(|loaded| {
                loaded.positions && loaded.positions_complete && !loaded.positions_stale
            }),
            stops: &|| {
                self.orders_known().ok()?;
                let store = self.cx.port.store();
                let goes = |id: &String| going.contains(id);
                let stops = store.orders.iter().filter(|order| {
                    order.symbol == symbol
                        && order.reduce_only
                        && order.kind == OrderType::StopLoss
                        // A level's own stop can't fire before its level has filled.
                        && order.parent_id.is_none()
                        && !goes(&order.id)
                        && !order.client_order_id.as_ref().is_some_and(goes)
                });
                Some(stops.map(open_stop).collect())
            },
            context: &|| self.host.context(&symbol),
            mint: &|| self.mint(),
            listed: &|id| {
                self.orders_known().ok()?;
                let store = self.cx.port.store();
                let ours = |order: &&Order| order.client_order_id.as_deref() == Some(id);
                let ours = store.orders.iter().filter(ours);
                let content = |order: &Order| Content {
                    stop: order.kind == OrderType::StopLoss,
                    side: order.side,
                    price: order.price,
                    amount: order.amount,
                };
                Some(
                    ours.map(|order| (order.id.clone(), content(order)))
                        .collect(),
                )
            },
            orders_read_at: self.cx.port.store().account_orders_read_at,
            writes: &self.writes,
            exchange_now,
            exchange_said,
        };
        Some(act(grid, &view))
    }

    fn mint(&self) -> String {
        let count = self.minted.get() + 1;
        self.minted.set(count);
        let nanos = (executor::now_ms() * 1e6) as u128;
        let high = self.seed.hash_one((count, nanos, 0u8));
        let low = self.seed.hash_one((count, nanos, 1u8)) as u32;
        safe_cex_engine::client_order_id::grid_id(high, low)
    }

    fn state(&self, grid: &GridBook) -> Value {
        let store = self.cx.port.store();
        grid.state(store.tickers.get(&grid.symbol).map(|ticker| ticker.mark))
    }

    fn ids(&self) -> Vec<String> {
        let grids = self.grids.borrow();
        grids.iter().map(|grid| grid.id.clone()).collect()
    }

    /// Gives every grid `event`, then lets each decide.
    fn advance(self: &Rc<Self>, event: impl Fn(&mut GridBook, f64)) {
        self.advance_with(|grid, view| event(grid, view.now));
    }

    fn advance_with(self: &Rc<Self>, event: impl Fn(&mut GridBook, &View<'_>)) {
        // Grids that have ended still look for their missing stops, also while the account is being
        // let go. Only where another server may trade already is nothing sent (lead, 2026-12-31).
        let leaving: Vec<String> = match self.frozen.get() {
            true => Vec::new(),
            false => {
                let leaving = self.leaving.borrow();
                leaving.iter().map(|grid| grid.id.clone()).collect()
            }
        };
        for id in self.ids().into_iter().chain(leaving) {
            let effects = self.with(&id, |grid, view| {
                event(grid, view);
                grid.step(view)
            });
            self.run(&id, effects.unwrap_or_default());
        }
        self.take_newer();
        self.publish();
        self.woken.notify_one();
    }

    fn epoch(&self, id: &str) -> Option<u64> {
        let (grids, leaving) = (self.grids.borrow(), self.leaving.borrow());
        let mut all = grids.iter().chain(leaving.iter());
        all.find(|grid| grid.id == id).map(|grid| grid.epoch)
    }

    /// Gives one grid an answer. One with an `epoch` is only for the grid that asked, not for a
    /// newer copy that has taken its place.
    fn settle(
        self: &Rc<Self>,
        id: &str,
        epoch: Option<u64>,
        event: impl FnOnce(&mut GridBook, f64),
    ) {
        if epoch.is_some() && self.epoch(id) != epoch {
            return;
        }
        // As in `advance_with`.
        let over = self.frozen.get() && self.find(id).is_err();
        let effects = self.with(id, |grid, view| {
            event(grid, view.now);
            if over { Vec::new() } else { grid.step(view) }
        });
        self.run(id, effects.unwrap_or_default());
        self.take_newer();
        self.publish();
        self.woken.notify_one();
    }

    fn publish(&self) {
        self.follow_ended();
        self.leaving.borrow_mut().retain(GridBook::has_missing);
        let mut states: Vec<Value> = {
            let grids = self.grids.borrow();
            grids.iter().map(|grid| self.state(grid)).collect()
        };
        let running = states.len();
        states.extend(self.unstored());
        let mut settled = json!(states);
        for state in settled.as_array_mut().into_iter().flatten() {
            state["unrealizedPnl"] = Value::Null;
            // Only an ended one has it here already.
            state.as_object_mut().map(|state| state.remove("saved"));
        }
        if *self.published.borrow() == settled {
            return;
        }
        self.published.replace(settled);
        // Built only for a frame that goes out: this runs on every price.
        for (state, grid) in states.iter_mut().zip(self.grids.borrow().iter()) {
            state["saved"] = pack(&grid.saved(self.cx.now_ms()));
        }
        self.cx
            .port
            .emit("grid:stateUpdate", json!({ "grids": states }).to_string());
        states.truncate(running);
        let stopped: Vec<Value> = states
            .into_iter()
            .filter(|state| state["status"] == "stopped")
            .collect();
        if stopped.is_empty() {
            return;
        }
        let mut grids = self.grids.borrow_mut();
        let (ended, left) = std::mem::take(&mut *grids)
            .into_iter()
            .partition(GridBook::is_stopped);
        *grids = left;
        drop(grids);
        let ended: Vec<GridBook> = ended;
        if self.lists.get() {
            self.record_ended(&ended, &stopped);
        }
        let missing = ended.into_iter().filter(GridBook::has_missing);
        self.leaving.borrow_mut().extend(missing);
        for state in stopped {
            self.remember_ended(state["id"].as_str().unwrap_or_default());
            // With the router's list, only once that has stored it.
            if !self.lists.get() {
                self.cx.port.emit("grid:complete", state.to_string());
            }
        }
    }

    fn ensure_driver(self: &Rc<Self>) {
        if self.started.replace(true) {
            return;
        }
        // Subscribed before the first order goes out, so no fill of it is missed.
        let mut changes = self.cx.port.subscribe();
        let watcher = self.clone();
        self.cx.spawn(async move {
            while let Some(change) = changes.recv().await {
                watcher.changed(&change);
            }
        });
        let inner = self.clone();
        self.cx.spawn(async move {
            loop {
                let now = inner.cx.now_ms();
                let due = {
                    let grids = inner.grids.borrow();
                    let leaving = inner.leaving.borrow();
                    let leaving = leaving.iter().filter(|_| !inner.frozen.get());
                    let due = grids.iter().chain(leaving);
                    let due = due.filter_map(|grid| grid.wake_at(now));
                    let newer = inner.newer.borrow();
                    let told = newer.iter().filter_map(|newer| newer.tell_at);
                    due.chain(told).min_by(f64::total_cmp)
                };
                match due {
                    None => inner.woken.notified().await,
                    Some(at) => {
                        let wait = (at - now).ceil().max(1.0) as u64;
                        if executor::timeout(wait, inner.woken.notified())
                            .await
                            .is_err()
                        {
                            inner.advance(|_, _| {});
                        }
                    }
                }
            }
        });
    }

    fn changed(self: &Rc<Self>, change: &Change) {
        let unread = || self.records.borrow().is_empty();
        if self.grids.borrow().is_empty() && self.leaving.borrow().is_empty() && unread() {
            return;
        }
        let (rows, unlisted) = if change.orders || change.resync {
            self.read_orders()
        } else {
            Default::default()
        };
        self.advance(|grid, now| {
            // Fills first: they carry the price a row's total does not.
            for fill in &change.fills {
                grid.fill(fill, now);
            }
            if !rows.is_empty() {
                grid.rows(
                    |id| rows.iter().find(|row| row.0 == id).map(|row| row.1),
                    now,
                );
            }
            grid.unlisted(&unlisted, now);
            if change.resync {
                grid.reconcile(now);
            }
        });
    }

    /// The fills of the grids' listed orders, and the ones that left the list.
    fn read_orders(&self) -> (Vec<(String, f64)>, Vec<String>) {
        let ours: HashSet<String> = {
            let grids = self.grids.borrow();
            let leaving = self.leaving.borrow();
            let all = grids.iter().chain(leaving.iter());
            all.flat_map(GridBook::live_ids).collect()
        };
        let rows: Vec<(String, f64)> = {
            let store = self.cx.port.store();
            let orders = store.orders.iter().filter(|order| ours.contains(&order.id));
            orders
                .map(|order| (order.id.clone(), order.filled))
                .collect()
        };
        let now: HashSet<String> = rows.iter().map(|row| row.0.clone()).collect();
        let before = self.listed.replace(now.clone());
        (rows, before.difference(&now).cloned().collect())
    }

    fn run(self: &Rc<Self>, id: &str, effects: Vec<Effect>) {
        let epoch = self.epoch(id);
        // The saved copy that names a new order leaves before the order does, so a grid restored
        // from it looks that order up instead of placing another.
        let places = |effect: &Effect| matches!(effect, Effect::Place { .. });
        if effects.iter().any(places) {
            self.publish();
        }
        let mut levels = levels_to_cancel(&effects);
        for effect in effects {
            match effect {
                Effect::Place { order } => {
                    let client_id = order.client_order_id.clone().unwrap_or_default();
                    let command = Command::PlaceOrders {
                        command: self.cx.port.next_command_id(),
                        orders: vec![*order],
                    };
                    self.cx.port.manages(&command);
                    self.place(id, client_id, command);
                }
                Effect::Cancel { reduces: false, .. } => {
                    // The first carries them all.
                    if !levels.is_empty() {
                        self.cancel(id, std::mem::take(&mut levels), false);
                    }
                }
                Effect::Cancel { key, id: order, .. } => self.cancel(id, vec![(key, order)], true),
                Effect::LookUp { key, client_id } => {
                    let Some(symbol) = self.symbol_of(id) else {
                        continue;
                    };
                    let command = Command::Query {
                        command: self.cx.port.next_command_id(),
                        query: Query::OrderByClientId {
                            symbol,
                            client_order_id: client_id.clone(),
                        },
                    };
                    let inner = self.clone();
                    self.send(id, epoch, command, move |grid, result, now| {
                        let same = {
                            let store = inner.cx.port.store();
                            let ours = |order: &&Order| {
                                order.client_order_id.as_deref() == Some(client_id.as_str())
                            };
                            store.orders.iter().filter(ours).count()
                        };
                        grid.looked_up(key, answer::looked_up(result), same, now)
                    });
                }
                Effect::ReadPositions => {
                    let command = Command::Venue {
                        command: self.cx.port.next_command_id(),
                        action: VenueAction::ReadPositions,
                    };
                    self.send(id, epoch, command, |grid, result, now| {
                        grid.positions_read(result.is_ok(), now)
                    });
                }
                Effect::ReadOrders => {
                    let command = Command::Venue {
                        command: self.cx.port.next_command_id(),
                        action: VenueAction::RefreshOrders { symbols: None },
                    };
                    // The store says when the list is there, and what it was asked after.
                    self.send(id, epoch, command, |_, _, _| {});
                }
                Effect::ReadFills { ids, from } => {
                    let Ok(symbol) = self.find(id) else {
                        continue;
                    };
                    let command = Command::Query {
                        command: self.cx.port.next_command_id(),
                        query: Query::Fills {
                            symbol: Some(symbol),
                            order_id: Some(ids.join(",")),
                            from_ms: Some(from),
                            to_ms: None,
                            // Without a limit it holds all of them.
                            limit: None,
                        },
                    };
                    self.send(id, epoch, command, move |grid, result, now| {
                        grid.fills_read(&ids, answer::fills_read(result), now)
                    });
                }
                Effect::Tell { message } => self.warn(id, &message),
            }
        }
    }

    fn send(
        self: &Rc<Self>,
        id: &str,
        epoch: Option<u64>,
        command: Command,
        settle: impl FnOnce(&mut GridBook, Result<String, VenueError>, f64) + 'static,
    ) {
        let answer = self.cx.port.command(command);
        let (inner, id) = (self.clone(), id.to_owned());
        self.cx.spawn(async move {
            let result = executor::timeout(ANSWER_MS, answer)
                .await
                .unwrap_or_else(|_| {
                    Err(VenueError::new("the exchange did not answer").outcome(Outcome::Unknown))
                });
            inner.settle(&id, epoch, |grid, now| settle(grid, result, now));
        });
    }

    /// Tells the grid that the answer is late after [`ANSWER_MS`], and then still waits for it. Only
    /// the exchange's own answer refuses a stop or names it, however late (lead, 2026-12-31).
    fn place(self: &Rc<Self>, id: &str, client_id: String, command: Command) {
        let mut answer = self.cx.port.command(command);
        let (inner, id) = (self.clone(), id.to_owned());
        self.cx.spawn(async move {
            // By client ID, as a newer copy may have taken the order over since.
            let settle = |result, late: bool| {
                inner.settle(&id, None, |grid, now| {
                    if let Some(key) = grid.key_of(&client_id) {
                        grid.placed(key, answer::placed(result), late, now);
                    }
                });
            };
            match executor::timeout(ANSWER_MS, &mut answer).await {
                Ok(result) => settle(result, false),
                Err(_) => {
                    let error = VenueError::new("the exchange did not answer");
                    settle(Err(error.outcome(Outcome::Unknown)), false);
                    settle(answer.await, true);
                }
            }
        });
    }

    /// By ID and symbol: an order the store has no row for yet is still the grid's own. All the
    /// `orders` share one command, which Hyperliquid takes as one action with an answer for each.
    fn cancel(self: &Rc<Self>, id: &str, orders: Vec<(Key, String)>, reduces: bool) {
        let Some(symbol) = self.symbol_of(id) else {
            return;
        };
        let (keys, ids): (Vec<Key>, Vec<String>) = orders.into_iter().unzip();
        let named = |id| CancelOrderRef {
            id,
            symbol: symbol.clone(),
        };
        let command = Command::CancelOrdersWithSymbols {
            command: self.cx.port.next_command_id(),
            orders: ids.into_iter().map(named).collect(),
            own_orders: true,
        };
        #[cfg(not(target_arch = "wasm32"))]
        let (answer, left) = {
            let left = Arc::new(Notify::new());
            let tell = left.clone();
            let sent: Sent = Arc::new(move || tell.notify_one());
            let reduces = reduces.then_some(symbol.as_str());
            let port = &self.cx.port;
            (port.cancel_own_orders(command, reduces, Some(sent)), left)
        };
        #[cfg(target_arch = "wasm32")]
        let (answer, left) = {
            let _ = reduces;
            let left = Rc::new(Notify::new());
            left.notify_one();
            (self.cx.port.command(command), left)
        };
        let (inner, epoch, id) = (self.clone(), self.epoch(id), id.to_owned());
        self.cx.spawn(async move {
            let outcomes = answered_once_sent(answer, &left).await.map_or_else(
                |_| vec![CancelOutcome::Unconfirmed; keys.len()],
                |result| answer::cancelled(result, keys.len()),
            );
            inner.settle(&id, epoch, |grid, now| {
                grid.cancels_answered(keys.into_iter().zip(outcomes), now);
            });
        });
    }
}
