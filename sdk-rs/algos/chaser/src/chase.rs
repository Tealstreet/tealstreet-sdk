use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

use safe_cex_algos::executor::Instant;
use safe_cex_algos::{AlgoStore, Scope};
use safe_cex_engine::error::VenueError;
use safe_cex_engine::model::{Order, OrderSide, OrderStatus, PositionSide};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

#[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
pub struct PhemexWrite<'a> {
    chase: &'a Chase,
    units: usize,
}

#[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
impl Drop for PhemexWrite<'_> {
    fn drop(&mut self) {
        let pending = &self.chase.phemex_writes;
        pending.set(pending.get() - self.units);
        self.chase.placing_ended.notify_waiters();
    }
}

/// `chase ... to <length>`: stop once the live price passes the threshold
/// in the unfavorable direction (up for buys, down for sells).
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Terminate {
    #[serde(rename = "type")]
    pub kind: TerminateKind,
    pub value: f64,
    #[serde(default)]
    pub anchor_price: f64,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum TerminateKind {
    Price,
    Percent,
    Usd,
}

/// The `chaser:start` payload, as the TS `ChaserOrderOptions`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ChaserOptions {
    pub symbol: String,
    pub size: f64,
    pub side: OrderSide,
    pub max_attempts: f64,
    #[serde(default)]
    pub reduce_only: Option<bool>,
    #[serde(default)]
    pub origin: Option<String>,
    #[serde(default)]
    pub account_name: Option<String>,
    #[serde(default)]
    pub terminate: Option<Terminate>,
    #[serde(default)]
    pub client_id: Option<String>,
    /// Set only by a TWAP starting its slice, never from a page's `chaser:start`.
    #[serde(skip_deserializing)]
    pub twap_id: Option<String>,
}

impl ChaserOptions {
    pub fn reduce_only(&self) -> bool {
        self.reduce_only == Some(true)
    }

    /// The position side an entry chase grows.
    pub fn entry_side(&self) -> PositionSide {
        match self.side {
            OrderSide::Buy => PositionSide::Long,
            OrderSide::Sell => PositionSide::Short,
        }
    }

    /// The position side a reduce-only chase closes.
    pub fn reduced_side(&self) -> PositionSide {
        match self.side {
            OrderSide::Buy => PositionSide::Short,
            OrderSide::Sell => PositionSide::Long,
        }
    }
}

/// One `store.activeChasers` row, as the TS `ActiveChaser`.
#[derive(Clone, Debug, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveChaser {
    pub id: String,
    pub symbol: String,
    pub size: f64,
    pub side: OrderSide,
    pub max_attempts: f64,
    #[serde(default)]
    pub reduce_only: bool,
    pub attempts: u32,
    pub is_stopped: bool,
    pub stop_reason: String,
    pub current_order_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub twap_id: Option<String>,
}

/// The `chaser:complete` event. `filled` is in placement units, clamped to
/// `[0, size]`, and may undercount a fill that lands during the final cancel.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChaserComplete {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    pub symbol: String,
    pub side: OrderSide,
    pub reduce_only: bool,
    pub size: f64,
    pub filled: f64,
    pub stop_reason: String,
    /// The chaser already told how a stop it had to retry ended; the page adds no outcome of its own.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub outcome_told: bool,
}

/// The fill in the unit of `PlaceOrderOpts.amount`.
pub fn placement_filled(order: &Order) -> f64 {
    match order
        .extra
        .as_ref()
        .and_then(|extra| extra.filled_in_placement_units)
    {
        Some(fill) if fill.is_finite() && fill >= 0.0 => fill,
        _ => order.filled,
    }
}

/// Closed means fully filled, whatever the row says: BloFin and Bitget close a
/// row by status alone, leaving its fill at what it last showed.
fn closed_filled(order: &Order, placed: Option<f64>) -> f64 {
    let filled = placement_filled(order);
    match placed {
        Some(placed) if order.status == OrderStatus::Closed => filled.max(placed),
        _ => filled,
    }
}

#[derive(Default)]
struct State {
    attempts: u32,
    stopped: bool,
    stop_reason: String,
    account_refused: bool,
    current: Vec<String>,
    orders_released: bool,
    /// The orders it let go: a hosted nuke names them, and never cancels them again.
    #[cfg(not(target_arch = "wasm32"))]
    released: Vec<String>,
    /// Orders that landed once it had let go: never cancelled yet, so a nuke still may.
    landed: Vec<String>,
    /// A nuke or disposal is settling this chase, so a halt no longer lets its orders go.
    taken_over: bool,
    ever: Vec<String>,
    /// Orders a store row showed filled or cancelled: a later snapshot may drop the row.
    ended: Vec<String>,
    /// Each order's size from its row, in placement units, kept after the row drops.
    row_amounts: HashMap<String, f64>,
    filled_by: HashMap<String, f64>,
    /// Fill events per order: the same fills a row's `filled` reports.
    event_fills: HashMap<String, f64>,
    fill_ids: HashSet<String>,
    /// Fills of orders whose placement has not answered yet: (order, fill, amount).
    early_fills: Vec<(String, Option<String>, f64)>,
    /// Cancelled orders the venue's own fills list has answered for.
    fills_read: HashSet<String>,
    /// The user was told an order's fill could not be read.
    fills_unread_told: bool,
    /// What each order was placed for, in placement units.
    placed: HashMap<String, f64>,
    remaining: f64,
    min_tick_distance: u32,
    pending_update: bool,
    fresh_order: bool,
    complete_emitted: bool,
    cancels_claimed: Vec<String>,
    /// Orders whose stop cancel the venue refused while the store still had them open.
    cancel_refused: Vec<(String, String, VenueError)>,
    #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
    capacity_refused_cancels: HashSet<String>,
    outcome_told: bool,
    /// A stop cancel ended without proof the order is gone.
    order_may_be_open: bool,
    placement_unknown: bool,
    last_partial_fill_at: Option<Instant>,
}

/// One chase: the TS `ChaserOrderInstance` state.
pub struct Chase {
    pub id: String,
    pub options: ChaserOptions,
    pub amendment: RefCell<crate::ChaserUpdate>,
    pub started_ms: f64,
    pub target_position_contracts: Option<f64>,
    /// The supervisor's tasks. Cleanup never aborts it mid-placement; it exits
    /// cooperatively once stopped, so a placement in flight is still cancelled.
    pub scope: Scope,
    /// The change watcher and timers, disposed first by cleanup.
    pub watch_scope: Scope,
    /// The hosted nuke that took this chase's orders over.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) cleanup: RefCell<Option<std::rc::Rc<safe_cex_algos::cleanup::NukeCleanup>>>,
    /// Notes finished orders until the completion is out, past the supervisor's scope.
    pub end_watch: Scope,
    /// Wakes the supervisor: a change arrived or the chase stopped.
    pub wake: Notify,
    /// Low bit owns cancel admission. Each pending cancel or cleanup holds two units.
    #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
    phemex_writes: Cell<usize>,
    pub dirty: Cell<Dirty>,
    /// A feed rejoin lost fill events; reconcile before the next replacement.
    pub needs_reconcile: Cell<bool>,
    /// The position moved with no fill to explain it: a fill the stream missed
    /// may sit behind an order row that still reads open.
    pub verify_fills: Cell<bool>,
    /// The symbol's position size when the watcher last looked.
    pub position_seen: Cell<Option<f64>>,
    /// Ticker changes seen, to tell a chase that has stopped getting market data.
    pub tickers_seen: Cell<u64>,
    /// It opens, and the account's live updates are missing: its order stays, and is not moved.
    #[cfg(not(target_arch = "wasm32"))]
    pub waits_for_updates: Cell<bool>,
    /// A re-quote was due while the chase waited for a price or updates: looked at again after.
    #[cfg(not(target_arch = "wasm32"))]
    pub held_back: Cell<bool>,
    /// When the last placement was answered, and whether its order was seen dropped right after.
    #[cfg(not(target_arch = "wasm32"))]
    pub landed: Cell<Option<(Instant, bool)>>,
    /// A placement is on the wire: its order may land, so nothing finishes the chase yet.
    placing: Cell<bool>,
    placing_ended: Notify,
    /// Counts `set_current`: a replacement's row has not been seen yet.
    placements: Cell<u32>,
    state: RefCell<State>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Dirty {
    pub orders: bool,
    pub positions: bool,
    pub tickers: bool,
}

impl Chase {
    pub fn new(
        id: String,
        options: ChaserOptions,
        store: &AlgoStore,
        scope: Scope,
        end_watch: Scope,
        started_ms: f64,
    ) -> Self {
        let target_position_contracts = (!options.reduce_only()).then(|| {
            let side = options.entry_side();
            let existing = store
                .positions
                .iter()
                .find(|position| position.symbol == options.symbol && position.side == side)
                .map_or(0.0, |position| position.contracts);
            existing.abs() + options.size
        });
        let watch_scope = scope.child();
        Self {
            amendment: RefCell::new(crate::ChaserUpdate::default()),
            id,
            started_ms,
            target_position_contracts,
            scope,
            watch_scope,
            #[cfg(not(target_arch = "wasm32"))]
            cleanup: RefCell::new(None),
            end_watch,
            wake: Notify::new(),
            dirty: Cell::new(Dirty::default()),
            needs_reconcile: Cell::new(false),
            verify_fills: Cell::new(false),
            position_seen: Cell::new(None),
            tickers_seen: Cell::new(0),
            #[cfg(not(target_arch = "wasm32"))]
            waits_for_updates: Cell::new(false),
            #[cfg(not(target_arch = "wasm32"))]
            held_back: Cell::new(false),
            #[cfg(not(target_arch = "wasm32"))]
            landed: Cell::new(None),
            placing: Cell::new(false),
            placing_ended: Notify::new(),
            #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
            phemex_writes: Cell::new(0),
            placements: Cell::new(0),
            state: RefCell::new(State {
                remaining: options.size,
                ..State::default()
            }),
            options,
        }
    }

    pub fn set_placing(&self, placing: bool) {
        self.placing.set(placing);
        if !placing {
            self.placing_ended.notify_waiters();
        }
    }

    pub fn is_placing(&self) -> bool {
        self.placing.get()
    }

    /// Until no placement is on the wire and what landed is in `current`.
    pub async fn placement_settled(&self) {
        while self.placing.get() {
            self.placing_ended.notified().await;
        }
    }

    #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
    pub async fn phemex_cancel(&self) -> PhemexWrite<'_> {
        let mut pending = self.begin_phemex_write();
        while self.phemex_writes.get() & 1 != 0 {
            self.placing_ended.notified().await;
        }
        self.phemex_writes.set(self.phemex_writes.get() + 1);
        pending.units += 1;
        pending
    }

    #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
    pub fn begin_phemex_write(&self) -> PhemexWrite<'_> {
        self.phemex_writes.set(self.phemex_writes.get() + 2);
        PhemexWrite {
            chase: self,
            units: 2,
        }
    }

    #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
    pub async fn phemex_writes_settled(&self) {
        while self.phemex_writes.get() != 0 {
            self.placing_ended.notified().await;
        }
    }

    pub fn placements(&self) -> u32 {
        self.placements.get()
    }

    pub fn mark_dirty(&self, change: Dirty) {
        let mut dirty = self.dirty.get();
        dirty.orders |= change.orders;
        dirty.positions |= change.positions;
        dirty.tickers |= change.tickers;
        self.dirty.set(dirty);
        self.wake.notify_one();
    }

    pub fn take_dirty(&self) -> Dirty {
        self.dirty.replace(Dirty::default())
    }

    pub fn increment_attempts(&self) {
        let mut state = self.state.borrow_mut();
        if f64::from(state.attempts) > self.max_attempts() {
            state.stopped = true;
            state.stop_reason = "Reached maximum number of attempts".into();
        } else {
            state.attempts += 1;
        }
    }

    pub fn mark_complete(&self, reason: &str) {
        {
            let mut state = self.state.borrow_mut();
            state.stopped = true;
            state.stop_reason = reason.into();
        }
        self.wake.notify_one();
    }

    /// The account's setup refused its order, as it would refuse any other.
    pub fn set_account_refused(&self) {
        self.state.borrow_mut().account_refused = true;
    }

    pub fn account_refused(&self) -> bool {
        self.state.borrow().account_refused
    }

    fn recalculate(state: &mut State, size: f64) {
        let remaining = size - state.filled_by.values().sum::<f64>();
        // Summed fills land a float hair off the size; that is filled.
        state.remaining = if remaining.abs() <= size.abs() * 1e-9 {
            0.0
        } else {
            remaining
        };
    }

    fn finish_if_filled(&self, state: &mut State, reason: &str) {
        Self::recalculate(state, self.options.size);
        if state.remaining <= 0.0 {
            state.stopped = true;
            state.stop_reason = reason.into();
        }
    }

    /// The order-row fill (WS status path). Unlike the TS assignment it only
    /// raises: a row lagging behind a fill event must not restore the
    /// remainder, or the replacement overfills.
    pub fn subtract_filled_size(&self, order: &Order) {
        let mut state = self.state.borrow_mut();
        let filled = closed_filled(order, state.placed.get(&order.id).copied());
        if filled > state.filled_by.get(&order.id).copied().unwrap_or(0.0) {
            state.last_partial_fill_at = Some(Instant::now());
            state.filled_by.insert(order.id.clone(), filled);
        }
        self.finish_if_filled(&mut state, "Fully filled already");
    }

    pub fn note_placed(&self, order_id: &str, amount: f64) {
        self.state
            .borrow_mut()
            .placed
            .insert(order_id.to_owned(), amount);
    }

    /// The row's fill, the whole order once it is Closed (see [`closed_filled`]).
    pub fn row_filled(&self, order: &Order) -> f64 {
        closed_filled(order, self.state.borrow().placed.get(&order.id).copied())
    }

    /// An incremental fill event. Malformed amounts never grow the remainder.
    /// A fill event; one delivered again under the same fill id counts once.
    pub fn add_fill_amount(&self, order_id: &str, fill_id: Option<&str>, amount: f64) {
        if !amount.is_finite() || amount <= 0.0 {
            return;
        }
        let mut state = self.state.borrow_mut();
        if let Some(fill_id) = fill_id
            && !state.fill_ids.insert(fill_id.to_owned())
        {
            return;
        }
        state.last_partial_fill_at = Some(Instant::now());
        let events = state.event_fills.entry(order_id.into()).or_default();
        *events += amount;
        let events = *events;
        let filled = state.filled_by.entry(order_id.into()).or_default();
        *filled = filled.max(events);
        self.finish_if_filled(&mut state, "Fully filled via fill events");
    }

    /// A fill for an order this chase does not know, seen while its placement is on the wire:
    /// the venue can report the fill before it answers the placement. [`Self::set_current`]
    /// counts it if the order proves to be this chase's.
    pub fn hold_early_fill(&self, order_id: &str, fill_id: Option<&str>, amount: f64) {
        if self.is_placing() {
            self.state.borrow_mut().early_fills.push((
                order_id.to_owned(),
                fill_id.map(str::to_owned),
                amount,
            ));
        }
    }

    pub fn note_fills_read(&self, ids: &[String]) {
        self.state
            .borrow_mut()
            .fills_read
            .extend(ids.iter().cloned());
    }

    pub fn fills_read(&self, order_id: &str) -> bool {
        self.state.borrow().fills_read.contains(order_id)
    }

    /// True the first time, for the caller that tells the user.
    pub fn claim_fills_unread(&self) -> bool {
        !std::mem::replace(&mut self.state.borrow_mut().fills_unread_told, true)
    }

    /// An absolute fill from REST or the store; only ever raises.
    pub fn set_filled_amount(&self, order_id: &str, total: f64) {
        let mut state = self.state.borrow_mut();
        if total > state.filled_by.get(order_id).copied().unwrap_or(0.0) {
            state.last_partial_fill_at = Some(Instant::now());
            state.filled_by.insert(order_id.into(), total);
            self.finish_if_filled(&mut state, "Fully filled via REST check");
        }
    }

    pub fn filled_by(&self, order_id: &str) -> f64 {
        self.state
            .borrow()
            .filled_by
            .get(order_id)
            .copied()
            .unwrap_or(0.0)
    }

    /// A stop cancel the venue refused: (order, symbol, refusal), told at completion.
    pub fn note_cancel_refused(&self, order_id: &str, symbol: &str, error: VenueError) {
        let mut state = self.state.borrow_mut();
        if !state.cancel_refused.iter().any(|(id, ..)| id == order_id) {
            state
                .cancel_refused
                .push((order_id.to_owned(), symbol.to_owned(), error));
        }
    }

    #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
    pub fn record_capacity_refused_cancel(&self, id: &str) -> bool {
        let mut state = self.state.borrow_mut();
        state.current.retain(|current| current != id);
        state.capacity_refused_cancels.insert(id.to_owned())
    }

    #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
    pub fn capacity_refused_cancel(&self, id: &str) -> bool {
        self.state.borrow().capacity_refused_cancels.contains(id)
    }

    #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
    pub fn has_capacity_refused_cancel(&self) -> bool {
        !self.state.borrow().capacity_refused_cancels.is_empty()
    }

    pub fn note_outcome_told(&self) {
        self.state.borrow_mut().outcome_told = true;
    }

    pub fn note_order_may_be_open(&self) {
        self.state.borrow_mut().order_may_be_open = true;
    }

    pub fn order_may_be_open(&self) -> bool {
        let state = self.state.borrow();
        state.order_may_be_open || state.placement_unknown || !state.landed.is_empty()
    }

    pub fn set_placement_unknown(&self, unknown: bool) {
        self.state.borrow_mut().placement_unknown = unknown;
    }

    pub fn outcome_told(&self) -> bool {
        self.state.borrow().outcome_told
    }

    pub fn take_cancel_refused(&self) -> Vec<(String, String, VenueError)> {
        std::mem::take(&mut self.state.borrow_mut().cancel_refused)
    }

    pub fn claim_complete_emission(&self) -> bool {
        let mut state = self.state.borrow_mut();
        !std::mem::replace(&mut state.complete_emitted, true)
    }

    pub fn filled_size(&self) -> f64 {
        let size = self.options.size;
        (size - self.state.borrow().remaining).clamp(0.0, size)
    }

    /// False when the chase had already let its orders go: these are nobody's to cancel.
    pub fn set_current(&self, ids: Vec<String>) -> bool {
        self.placements.set(self.placements.get() + 1);
        let mut state = self.state.borrow_mut();
        for id in &ids {
            if !state.ever.contains(id) {
                state.ever.push(id.clone());
            }
        }
        let early = std::mem::take(&mut state.early_fills);
        let kept = !state.orders_released;
        if kept {
            state.current = ids;
        }
        drop(state);
        for (order_id, fill_id, amount) in early {
            if self.placed_order(&order_id) {
                self.add_fill_amount(&order_id, fill_id.as_deref(), amount);
            }
        }
        kept
    }

    fn placed_order(&self, order_id: &str) -> bool {
        self.state.borrow().ever.iter().any(|id| id == order_id)
    }

    /// Orders it holds now are let go; one landing later too, unless [`Self::take_over`].
    pub fn release_orders(&self) {
        let mut state = self.state.borrow_mut();
        state.orders_released = !state.taken_over;
        #[cfg(not(target_arch = "wasm32"))]
        {
            let released = std::mem::take(&mut state.current);
            state.released.extend(released);
        }
        #[cfg(target_arch = "wasm32")]
        state.current.clear();
    }

    pub fn set_landed(&self, ids: Vec<String>) {
        self.state.borrow_mut().landed = ids;
    }

    pub fn landed(&self) -> Vec<String> {
        self.state.borrow().landed.clone()
    }

    /// A nuke takes back the orders that landed after the chase let go, to cancel them.
    pub fn reclaim_landed(&self) {
        let mut state = self.state.borrow_mut();
        let landed = std::mem::take(&mut state.landed);
        state.current.extend(landed);
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn take_released(&self) -> Vec<String> {
        std::mem::take(&mut self.state.borrow_mut().released)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn placement_unknown(&self) -> bool {
        self.state.borrow().placement_unknown
    }

    /// A nuke or disposal settles this chase, an order still on its way included.
    pub fn take_over(&self) {
        let mut state = self.state.borrow_mut();
        state.taken_over = true;
        state.orders_released = false;
    }

    pub fn taken_over(&self) -> bool {
        self.state.borrow().taken_over
    }

    /// True once per order, for the task that will cancel it.
    pub fn claim_cancel(&self, id: &str) -> bool {
        let mut state = self.state.borrow_mut();
        let claimed = state.cancels_claimed.iter().any(|other| other == id);
        if !claimed {
            state.cancels_claimed.push(id.to_owned());
        }
        !claimed
    }

    pub fn drop_current(&self, id: &str) {
        self.state
            .borrow_mut()
            .current
            .retain(|current| current != id);
    }

    /// The venue now shows this order under its own id.
    pub fn adopt_venue_id(&self, placed: &str, venue_id: &str) {
        let mut state = self.state.borrow_mut();
        let State {
            current, landed, ..
        } = &mut *state;
        if let Some(id) = current.iter_mut().chain(landed).find(|id| *id == placed) {
            *id = venue_id.to_owned();
        }
        if !state.ever.iter().any(|id| id == venue_id) {
            state.ever.push(venue_id.to_owned());
        }
    }

    pub fn take_current(&self) -> Vec<String> {
        std::mem::take(&mut self.state.borrow_mut().current)
    }

    pub fn current(&self) -> Vec<String> {
        self.state.borrow().current.clone()
    }

    pub fn ever(&self) -> Vec<String> {
        self.state.borrow().ever.clone()
    }

    pub fn note_ended(&self, order_id: &str) {
        let mut state = self.state.borrow_mut();
        if !state.ended.iter().any(|id| id == order_id) {
            state.ended.push(order_id.to_owned());
        }
    }

    pub fn note_row_amount(&self, order_id: &str, amount: f64) {
        self.state
            .borrow_mut()
            .row_amounts
            .insert(order_id.to_owned(), amount);
    }

    pub fn forget_row_amount(&self, order_id: &str) {
        self.state.borrow_mut().row_amounts.remove(order_id);
    }

    /// Fills cover the whole order, sized by its placement rounded to `step` (as the
    /// venue rests it) or a row in placement units: nothing of it can still rest.
    /// An order of unknown size is never covered.
    pub fn fully_filled(&self, order_id: &str, step: Option<f64>) -> bool {
        let filled = self.filled_by(order_id);
        let state = self.state.borrow();
        let rests = match (state.placed.get(order_id), step) {
            // An opening order is sent rounded down (TEAL-1400), a reduce-only one to the nearest step.
            (Some(placed), Some(step)) if step.is_finite() && step > 0.0 => {
                if self.options.reduce_only() {
                    adjust(*placed, step)
                } else {
                    safe_cex_engine::num::floor_to_step(*placed, step)
                }
            }
            (Some(placed), _) => *placed,
            (None, _) => state.row_amounts.get(order_id).copied().unwrap_or(0.0),
        };
        rests > 0.0 && filled >= rests * (1.0 - 1e-9)
    }

    pub fn seen_ended(&self, order_id: &str) -> bool {
        self.state.borrow().ended.iter().any(|id| id == order_id)
    }

    pub fn is_stopped(&self) -> bool {
        self.state.borrow().stopped
    }

    pub fn stop_reason(&self) -> String {
        self.state.borrow().stop_reason.clone()
    }

    pub fn remaining(&self) -> f64 {
        self.state.borrow().remaining
    }

    pub fn min_tick_distance(&self) -> u32 {
        self.state.borrow().min_tick_distance
    }

    pub fn bump_tick_distance(&self) {
        self.state.borrow_mut().min_tick_distance += 1;
    }

    pub fn pending_update(&self) -> bool {
        self.state.borrow().pending_update
    }

    pub fn set_pending_update(&self, pending: bool) {
        self.state.borrow_mut().pending_update = pending;
    }

    pub fn take_fresh_order(&self) -> bool {
        std::mem::replace(&mut self.state.borrow_mut().fresh_order, false)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn has_fresh_order(&self) -> bool {
        self.state.borrow().fresh_order
    }

    /// Its order is gone: whether the venue dropped it as it landed. Once seen so it stays so,
    /// until the next placement. A later cancel is somebody's.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn dropped_on_landing(&self, within_ms: u128) -> bool {
        let Some((at, seen)) = self.landed.get() else {
            return false;
        };
        let dropped = seen || at.elapsed().as_millis() <= within_ms;
        self.landed.set(Some((at, dropped)));
        dropped
    }

    pub fn set_fresh_order(&self, fresh: bool) {
        self.state.borrow_mut().fresh_order = fresh;
    }

    pub fn since_last_partial_fill_ms(&self) -> Option<u128> {
        self.state
            .borrow()
            .last_partial_fill_at
            .map(|at| at.elapsed().as_millis())
    }

    pub fn should_terminate(&self, price: f64) -> bool {
        let Some(terminate) = &self.options.terminate else {
            return false;
        };
        if !price.is_finite() || price <= 0.0 {
            return false;
        }
        let buy = self.options.side == OrderSide::Buy;
        let threshold = match terminate.kind {
            TerminateKind::Price => terminate.value,
            TerminateKind::Percent if buy => {
                terminate.anchor_price * (1.0 + terminate.value / 100.0)
            }
            TerminateKind::Percent => terminate.anchor_price * (1.0 - terminate.value / 100.0),
            TerminateKind::Usd if buy => terminate.anchor_price + terminate.value,
            TerminateKind::Usd => terminate.anchor_price - terminate.value,
        };
        if buy {
            price >= threshold
        } else {
            price <= threshold
        }
    }

    pub fn active(&self) -> ActiveChaser {
        let state = self.state.borrow();
        ActiveChaser {
            id: self.id.clone(),
            symbol: self.options.symbol.clone(),
            size: self.options.size,
            side: self.options.side,
            max_attempts: self.max_attempts(),
            reduce_only: self.options.reduce_only(),
            attempts: state.attempts,
            is_stopped: state.stopped,
            stop_reason: state.stop_reason.clone(),
            current_order_ids: state.current.clone(),
            origin: self.options.origin.clone(),
            twap_id: self.options.twap_id.clone(),
        }
    }

    pub fn max_attempts(&self) -> f64 {
        self.amendment
            .borrow()
            .max_attempts
            .unwrap_or(self.options.max_attempts)
    }
}

/// The TS `adjust`: round to a multiple of `step`, then to its decimals.
pub fn adjust(value: f64, step: f64) -> f64 {
    let multiplier = 1.0 / step;
    let adjusted = (value * multiplier).round() / multiplier;
    let factor = 10f64.powi(decimals(step));
    (adjusted * factor).round() / factor
}

fn decimals(step: f64) -> i32 {
    if step.fract() == 0.0 {
        return 0;
    }
    let text = format!("{step}");
    if let Some((_, exponent)) = text.split_once('e') {
        return exponent.trim_start_matches('-').parse().unwrap_or(0);
    }
    text.split_once('.')
        .map_or(0, |(_, fraction)| fraction.len() as i32)
}
