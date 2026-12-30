//! One grid's state, and what it does next. Pure: events go in, [`Effect`]s come out, and
//! the factory runs them. Every rule about an answer comes from `outcome.rs`; this file
//! decides when to ask.
//!
//! [`GridBook::step`] derives each level's next write from what is known now, so a late
//! fill, a refused order and a resume all take the same path.

use std::collections::{BTreeMap, VecDeque};

use safe_cex_engine::engine::Fill;
use safe_cex_engine::model::{
    AttachedStopScope, OrderSide, OrderType, PlaceOrderOpts, TimeInForce,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::answer::{AttachedRow, Found, Placed, Status, StopLeg};
use crate::ledger::Ledger;
use crate::outcome::*;
use crate::plan::{
    Fees, GridParams, GridPlan, GridSide, MAX_GRID_LEVELS, MIN_GRID_LEVELS, Margin, MarketRules,
    PlanContext, Quote, Spacing, StartRefusal, Terms, plan, stop_fill_price,
};
use crate::reanchor::{Reanchor, ReanchorInput, moved, reanchor};
use crate::rounding::{Round, steps, to_step};

pub(crate) type Key = u64;

/// The grid's own pace for writes that protect nothing: 8 a second.
const PACE_MS: f64 = 125.0;
/// Between a stop or close proven unsent and its next try.
const PROTECTION_RETRY_MS: f64 = 250.0;
/// A fill and the position it changes arrive in different frames.
const POSITION_GRACE_MS: f64 = 5_000.0;
const POSITION_REREAD_MS: f64 = 2_000.0;
const POST_ONLY_RETRY_MS: f64 = 1_000.0;
/// The longest a restored grid's cancels wait for the stops of its part fills.
pub(crate) const RESTORE_STOPS_MS: f64 = 30_000.0;
const KEPT_ENDED_ORDERS: usize = 512;
const KEPT_STRAY_FILLS: usize = 256;
/// A closing order rests at least this long before a larger one takes its place, so that a level
/// filling in many small parts doesn't cancel it for each of them.
const CLOSE_RESTS_MS: f64 = 2_000.0;
/// Between two closing orders replaced anywhere in the grid. Each takes a cancel, a read and a
/// new order, and the server allows a user 16 writes and 8 reads a second.
const CLOSE_PACE_MS: f64 = 500.0;
/// How long a level's separate stop stays before a larger one follows, and the time between two
/// that only tidy up, anywhere in the grid. A level's first stop, and one a cancel waits for,
/// never wait.
const STOP_RESTS_MS: f64 = 1_000.0;
const STOP_PACE_MS: f64 = 250.0;
/// A level with more separate stops than this drops the surplus without leaving room for others.
const MOST_STOPS: usize = 3;
/// What the grids of one account may send at once and then each second, below the 128 and 16
/// that the server allows a user (`venue_budget.rs`), so that a cancel by hand still gets through.
const WRITE_BURST: f64 = 112.0;
const WRITES_PER_MS: f64 = 14.0 / 1_000.0;
/// Cancels of one order in a row without an answer before the grid pauses and says so.
const LOST_CANCELS: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Role {
    Open(usize),
    /// The stop the venue made with the level.
    Attached(usize),
    /// A separate stop.
    Stop(usize),
    Close(usize),
    /// A market close: of one level's unprotected fill, or of everything.
    Market(Option<usize>),
    /// A stop placed by a grid this one replaced, for a level it no longer has.
    Leftover,
}

impl Role {
    fn is_stop(self) -> bool {
        matches!(self, Self::Attached(_) | Self::Stop(_) | Self::Leftover)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum State {
    Sending,
    /// May exist. Counted as live, never resent.
    Unknown,
    Live,
    Ended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Cancel {
    No,
    Sent,
    /// Accepted: the order is read for what filled first.
    Answered,
    Lost,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Order {
    role: Role,
    client_id: Option<String>,
    id: Option<String>,
    /// The limit or trigger price.
    price: f64,
    amount: f64,
    /// The most any source has reported.
    filled: f64,
    /// What fill events alone add up to, so a fill read before its event counts once.
    from_events: f64,
    state: State,
    cancel: Cancel,
    #[serde(skip)]
    checks: usize,
    /// Cancels in a row that had no answer.
    #[serde(skip)]
    lost_cancels: u32,
    #[serde(skip)]
    check_at: Option<f64>,
    #[serde(skip)]
    reading: bool,
    #[serde(skip)]
    /// A read found it open.
    rested: bool,
    #[serde(skip)]
    /// It left the open orders while a read was out, so that read may be too old.
    read_again: bool,
    /// A stop sent for the whole position, so it can close more than its own size.
    whole_position: bool,
    /// Sent to replace a stop that would also close part of what the user added. That one
    /// still covers the fill if this one fails.
    replaces: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Level {
    open: Option<Key>,
    attached: Option<Key>,
    stops: Vec<Key>,
    closes: Vec<Key>,
    markets: Vec<Key>,
    filled: f64,
    closed: f64,
    refusals: u32,
    #[serde(skip)]
    retry_at: f64,
    /// Its opening order must go: the stop is refused, gone or unconfirmed.
    condemned: bool,
    stop_refused: bool,
    stop_retries: u32,
    #[serde(skip)]
    protect_at: f64,
    /// No separate stop could be placed, and why.
    stop_failed: Option<String>,
    close_due: bool,
    close_retries: u32,
    cancel_closes: bool,
    #[serde(skip)]
    close_rests_until: f64,
    #[serde(skip)]
    stop_rests_until: f64,
    /// The user knows that part of this fill has no stop.
    told_bare: bool,
    /// The client ID its stop was sent with, in case no list ever shows it.
    stop_client_id: Option<String>,
    /// Its unconfirmed stop was read once more, after the user began to share the position.
    #[serde(skip)]
    looked_again: bool,
    /// No replacement for a stop that is too large could be placed.
    replace_failed: bool,
    /// The user knows that a stop can also close part of what they added.
    told_too_large: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OnDuration {
    Keep,
    Close,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Running,
    Paused,
    Stopping { close: bool },
    Stopped,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Effect {
    Place {
        order: Box<PlaceOrderOpts>,
    },
    Cancel {
        key: Key,
        id: String,
        /// It can only reduce the position.
        reduces: bool,
    },
    LookUp {
        key: Key,
        client_id: String,
    },
    ReadPositions,
    Tell {
        message: String,
    },
}

/// Counts what the account's grids send, so that stops for bare fills never run into the
/// server's own limit: a refused stop closes its fill.
#[derive(Default)]
pub(crate) struct Allowance {
    /// Spent and not yet earned back, and when that was counted.
    spent: std::cell::Cell<(f64, f64)>,
}

impl Allowance {
    fn spent(&self, now: f64) -> f64 {
        let (spent, at) = self.spent.get();
        (spent - (now - at).max(0.0) * WRITES_PER_MS).max(0.0)
    }

    fn spend(&self, writes: usize, now: f64) {
        let spent = (self.spent(now) + writes as f64).min(WRITE_BURST);
        self.spent.set((spent, now));
    }

    /// When this many are left, if nothing else is sent.
    fn ready_at(&self, writes: usize, now: f64) -> f64 {
        now + (self.spent(now) + writes as f64 - WRITE_BURST).max(0.0) / WRITES_PER_MS
    }
}

/// What the grid sees when it decides.
pub(crate) struct View<'a> {
    pub now: f64,
    pub quote: Option<Quote>,
    /// The account's position on the symbol, positive on the grid's side.
    pub live: f64,
    pub context: &'a dyn Fn() -> Result<PlanContext, String>,
    pub mint: &'a dyn Fn() -> String,
    /// Whether the account's open orders hold one with this client ID, if they are known.
    pub listed: &'a dyn Fn(&str) -> Option<bool>,
    pub writes: &'a Allowance,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Settings {
    pub reanchor: bool,
    pub on_duration: OnDuration,
    pub duration_ms: Option<f64>,
}

pub(crate) struct GridBook {
    pub(crate) id: String,
    pub(crate) symbol: String,
    params: GridParams,
    settings: Settings,
    market: MarketRules,
    fees: Fees,
    /// The admitted plan, whose size and notional cap every later one.
    start: GridPlan,
    plan: GridPlan,
    /// The fees and market rules `start` and `plan` were worked out with. A copy is checked
    /// with them, because the account's fees may have changed since.
    start_terms: Terms,
    plan_terms: Terms,
    moving: Option<(GridPlan, Terms)>,
    moved_at: Option<f64>,
    move_refused: Option<String>,
    levels: Vec<Level>,
    orders: BTreeMap<Key, Order>,
    ended: VecDeque<Order>,
    strays: VecDeque<Fill>,
    next_key: Key,
    ledger: Ledger,
    mode: Mode,
    reason: Option<StopReason>,
    detail: String,
    started_at: f64,
    paced_until: f64,
    closes_paced_until: f64,
    stops_paced_until: f64,
    /// When what waits for the write allowance can go.
    writes_at: f64,
    /// Fills may have been missed: place only protection until the venue is read again.
    uncertain: bool,
    mismatch_since: Option<f64>,
    /// A read showed the position larger than what the grid holds, so part of it is the user's.
    shared: bool,
    reading_positions: bool,
    read_positions_at: f64,
    /// A position read that began after the last change to what the grid holds.
    positions_fresh: bool,
    /// Something filled while the position was being read, so that read proves nothing.
    read_outdated: bool,
    close_retries: u32,
    close_retry_at: f64,
    close_after_closes: bool,
    close_given_up: bool,
    /// Until then a restored grid's cancels wait for the stops of its part fills.
    stops_first_until: Option<f64>,
    /// How often the trader or a re-anchor has changed the grid, to tell an older copy from a
    /// newer one.
    revision: u32,
    /// Taken up from a client's copy.
    from_copy: bool,
    /// The copy matches its own plan.
    adds_up: bool,
    /// It has run since it was taken up, so it may have orders no other copy knows.
    ran: bool,
    /// Another device says the trader stopped it.
    stopped_elsewhere: bool,
    told_leftover: bool,
    /// Tells its answers from those of a grid it replaced.
    pub(crate) epoch: u64,
    /// Whether [`Self::allowed`] has had an answer for it.
    checked: bool,
    /// Why that copy can't be trusted. Such a grid only protects what it holds.
    copy_refused: Option<String>,
    effects: Vec<Effect>,
}

/// What a client keeps so that another server can take the grid up again (contract,
/// section 9). It comes back from the client, so [`GridBook::restore`] checks it.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Saved {
    params: GridParams,
    settings: Settings,
    start: GridPlan,
    plan: GridPlan,
    start_terms: Terms,
    plan_terms: Terms,
    pub(crate) revision: u32,
    /// Sticky, so another server doesn't take up what this one refused.
    copy_refused: Option<String>,
    moved_at: Option<f64>,
    levels: Vec<Level>,
    orders: Vec<(Key, Order)>,
    /// Size, average, realised and fees.
    ledger: [f64; 4],
    running: bool,
    reason: Option<StopReason>,
    detail: String,
    started_at: f64,
}

/// What the trader reads when a copy is refused, after the reason.
const REFUSED: &str = "so it can’t resume. Its stops stay and its open levels are cancelled. Stop it and start a new grid";

impl Saved {
    /// Works both plans out again from the parameters. Margin and minimum sizes are left to
    /// [`GridBook::allowed`]: they decide whether a grid may run, not which orders it has.
    fn adds_up(&self, live: Terms) -> bool {
        let context = |terms: Terms| PlanContext {
            market: terms.market,
            fees: terms.fees,
            margin: Margin::Cross { equity: f64::MAX },
            maintenance_rate: 0.0,
            open_orders_left: None,
        };
        let same_market = |terms: Terms| {
            terms.market.amount_step == live.market.amount_step
                && terms.market.contract_size == live.market.contract_size
        };
        let start = plan(&self.params, &context(self.start_terms));
        let now = match self.plan.shift {
            0 => start.clone(),
            shift => moved(&self.params, &context(self.plan_terms), &self.start, shift),
        };
        same_market(self.start_terms)
            && same_market(self.plan_terms)
            && start.is_ok_and(|start| {
                start.same_orders(&self.start) && start.notional == self.start.notional
            })
            && now.is_ok_and(|now| now.same_orders(&self.plan))
    }

    fn is_sound(&self, marker: &str) -> bool {
        let count = self.levels.len();
        let orders: BTreeMap<Key, &Order> = self
            .orders
            .iter()
            .map(|(key, order)| (*key, order))
            .collect();
        let is = |key: &Key, role: Role| orders.get(key).is_some_and(|order| order.role == role);
        let amounts = |order: &Order| {
            let filled = [order.filled, order.from_events];
            order.price > 0.0 && order.amount > 0.0 && filled.iter().all(|filled| *filled >= 0.0)
        };
        let named = |order: &Order| {
            let ours = |id: &String| id.starts_with(marker);
            order.client_id.as_ref().is_none_or(ours)
                && (order.client_id.is_some() || matches!(order.role, Role::Attached(_)))
        };
        (MIN_GRID_LEVELS as usize..=MAX_GRID_LEVELS as usize).contains(&count)
            && self.plan.levels.len() == count
            && self.start.levels.len() == count
            && self.plan.side == self.params.side
            && self.plan.stop_price > 0.0
            // One on the wrong side of the levels would close a fill at once.
            && self.plan.levels.iter().all(|level| match self.plan.side {
                GridSide::Long => self.plan.stop_price < level.open,
                GridSide::Short => self.plan.stop_price > level.open,
            })
            && self.settings.duration_ms.is_none_or(|ms| ms > 0.0)
            && self.params.max_loss > 0.0
            && self.ledger[..2].iter().all(|value| *value >= 0.0)
            && orders.len() == self.orders.len()
            && self.orders.iter().all(|(_, order)| {
                let index = match order.role {
                    Role::Open(at) | Role::Attached(at) | Role::Stop(at) | Role::Close(at) => at,
                    Role::Market(at) => at.unwrap_or(0),
                    Role::Leftover => 0,
                };
                index < count && amounts(order) && named(order)
            })
            && self.levels.iter().enumerate().all(|(at, level)| {
                level.filled >= 0.0
                    && level.closed >= 0.0
                    && level.open.iter().all(|key| is(key, Role::Open(at)))
                    && level.attached.iter().all(|key| is(key, Role::Attached(at)))
                    && level.stops.iter().all(|key| is(key, Role::Stop(at)))
                    && level.closes.iter().all(|key| is(key, Role::Close(at)))
                    && level
                        .markets
                        .iter()
                        .all(|key| is(key, Role::Market(Some(at))))
            })
    }
}

impl Order {
    fn being_read(&self) -> bool {
        self.reading || self.check_at.is_some()
    }

    /// Its look-ups ran out without an answer.
    fn is_lost(&self) -> bool {
        let nameless = self.state == State::Live && self.id.is_none();
        let unsettled = self.state == State::Unknown || self.cancel == Cancel::Lost || nameless;
        unsettled && !self.being_read()
    }
}

impl GridBook {
    pub(crate) fn new(
        id: String,
        symbol: String,
        params: GridParams,
        settings: Settings,
        terms: Terms,
        plan: GridPlan,
        now: f64,
    ) -> Self {
        Self {
            id,
            symbol,
            params,
            settings,
            market: terms.market,
            fees: terms.fees,
            moving: None,
            moved_at: None,
            move_refused: None,
            levels: vec![Level::default(); plan.levels.len()],
            orders: BTreeMap::new(),
            ended: VecDeque::new(),
            strays: VecDeque::new(),
            next_key: 1,
            ledger: Ledger::new(params.side, terms.market.contract_size),
            start: plan.clone(),
            plan,
            start_terms: terms,
            plan_terms: terms,
            mode: Mode::Running,
            reason: None,
            detail: String::new(),
            started_at: now,
            paced_until: 0.0,
            closes_paced_until: 0.0,
            stops_paced_until: 0.0,
            writes_at: 0.0,
            uncertain: false,
            mismatch_since: None,
            shared: false,
            reading_positions: false,
            read_positions_at: 0.0,
            positions_fresh: false,
            read_outdated: false,
            close_retries: 0,
            close_retry_at: 0.0,
            close_after_closes: false,
            close_given_up: false,
            stops_first_until: None,
            revision: 0,
            adds_up: true,
            ran: false,
            stopped_elsewhere: false,
            told_leftover: false,
            epoch: 0,
            from_copy: false,
            checked: false,
            copy_refused: None,
            effects: Vec::new(),
        }
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.mode == Mode::Stopped
    }

    pub(crate) fn side(&self) -> GridSide {
        self.params.side
    }

    pub(crate) fn saved(&self) -> Value {
        json!(Saved {
            params: self.params,
            settings: self.settings,
            start: self.start.clone(),
            plan: self.plan.clone(),
            start_terms: self.start_terms,
            plan_terms: self.plan_terms,
            revision: self.revision,
            copy_refused: self.copy_refused.clone(),
            moved_at: self.moved_at,
            levels: self.levels.clone(),
            orders: self
                .orders
                .iter()
                .map(|(key, order)| (*key, order.clone()))
                .collect(),
            ledger: [
                self.ledger.size,
                self.ledger.average,
                self.ledger.realised,
                self.ledger.fees,
            ],
            running: self.mode == Mode::Running,
            reason: self.reason,
            detail: self.detail.clone(),
            started_at: self.started_at,
        })
    }

    /// A saved grid, paused, with nothing about its orders or position taken as known. Its
    /// first step reads them all, cancels what still rests and protects what filled.
    pub(crate) fn restore(
        id: String,
        symbol: String,
        saved: Option<Saved>,
        terms: Terms,
        marker: &str,
        now: f64,
    ) -> Result<Self, String> {
        let saved = saved
            .filter(|saved| saved.is_sound(marker))
            .ok_or("The saved grid couldn’t be read")?;
        let adds_up = saved.adds_up(terms);
        let mut grid = Self::new(
            id,
            symbol,
            saved.params,
            saved.settings,
            terms,
            saved.start,
            saved.started_at,
        );
        grid.start_terms = saved.start_terms;
        grid.plan_terms = saved.plan_terms;
        grid.revision = saved.revision;
        grid.from_copy = true;
        grid.adds_up = adds_up;
        let [size, average, realised, fees] = saved.ledger;
        grid.ledger = grid.ledger.restored(size, average, realised, fees);
        grid.plan = saved.plan;
        grid.moved_at = saved.moved_at;
        grid.levels = saved.levels;
        grid.next_key = saved
            .orders
            .iter()
            .map(|(key, _)| key + 1)
            .max()
            .unwrap_or(1);
        grid.orders = saved.orders.into_iter().collect();
        for order in grid.orders.values_mut() {
            order.reading = false;
            order.check_at = None;
            order.cancel = Cancel::No;
            if order.state != State::Ended {
                order.state = State::Unknown;
            }
        }
        grid.mode = Mode::Paused;
        if saved.running || saved.reason.is_none() {
            grid.reason = Some(StopReason::ServerRestart);
        } else {
            grid.reason = saved.reason;
            grid.detail = saved.detail;
        }
        grid.stops_first_until = Some(now + RESTORE_STOPS_MS);
        grid.reconcile(now);
        if let Some(refused) = saved.copy_refused {
            grid.refuse_copy(refused);
        } else if !adds_up {
            grid.refuse_copy(format!(
                "This device’s copy of the grid doesn’t match the plan it was started with, {REFUSED}"
            ));
        }
        Ok(grid)
    }

    /// The copy is older than the trader's last change. `unknown` names the open orders it
    /// doesn't know, if any are listed.
    pub(crate) fn refuse_older(&mut self, unknown: Option<String>) {
        if self.from_copy && self.copy_refused.is_none() {
            let orders = match unknown {
                Some(orders) => format!(
                    "These newer orders of it are still open: {orders}. Open the grid on the device you last changed it on, or cancel them and close what has filled yourself"
                ),
                None => "It may have newer orders open that this copy doesn’t know, so check your open orders".into(),
            };
            self.refuse_copy(format!(
                "This device’s copy of the grid is older than the grid’s last change, {REFUSED}. {orders}"
            ));
        }
    }

    pub(crate) fn refuse_stopped(&mut self) {
        self.stopped_elsewhere = true;
        if self.from_copy && self.copy_refused.is_none() {
            self.refuse_copy(format!(
                "This grid was stopped on another device, {REFUSED}. Check your open orders"
            ));
        }
    }

    /// Whether a newer copy may take this grid's place. Not once it has run: it could have
    /// orders and fills of its own that no other copy knows. Nor once the trader stopped it.
    pub(crate) fn is_replaceable(&self) -> bool {
        self.from_copy && !self.ran && !self.stopped_elsewhere && self.mode == Mode::Paused
    }

    /// Whether it knows what became of its levels.
    pub(crate) fn has_read_levels(&self) -> bool {
        let level = |role: Role| matches!(role, Role::Open(_) | Role::Attached(_));
        !self.any(|order| level(order.role) && order.being_read())
    }

    /// Takes the place of `old`, which came from an older copy of the same grid, and takes
    /// over what that one sent. Refuses when `old` left levels resting that this copy doesn't
    /// know: then the two went different ways, and neither knows everything.
    pub(crate) fn take_over(&mut self, old: &Self, now: f64) -> bool {
        let sent = || old.orders.values().chain(&old.ended);
        let known = |order: &Order| order.client_id.as_deref().is_some_and(|id| self.knows(id));
        // A level this copy has forgotten ended long ago, so it neither rests nor has a stop.
        let apart = |order: &Order| {
            let holds = matches!(order.role, Role::Open(index)
                if old.levels[index].open.is_some_and(|key| old.orders[&key].client_id == order.client_id)
                    && old.attached_covers(index));
            matches!(order.role, Role::Open(_) | Role::Close(_))
                && (order.rested || holds)
                && !known(order)
        };
        if !self.adds_up || self.symbol != old.symbol || sent().any(apart) {
            return false;
        }
        // An order's index says which level it is for only while both mean the same level.
        let same_level = |index: usize| {
            let open = self.levels.get(index).and_then(|level| level.open);
            open.and_then(|key| self.orders[&key].client_id.as_deref())
                .is_some_and(|id| old.knows(id))
        };
        let taken: Vec<Order> = sent()
            .filter(|order| order.client_id.is_some() && !known(order))
            .filter_map(|order| {
                let role = match order.role {
                    // It ended and closed nothing, so there is nothing to book.
                    _ if order.state == State::Ended && order.filled == 0.0 => return None,
                    // Beside a stop of its own, one that is still open would be one too many.
                    Role::Stop(index)
                        if same_level(index)
                            && (order.state == State::Ended
                                || self.levels[index].stops.is_empty()) =>
                    {
                        order.role
                    }
                    Role::Stop(_) | Role::Leftover if order.state != State::Ended => Role::Leftover,
                    Role::Market(Some(index)) if same_level(index) => order.role,
                    _ => return None,
                };
                Some(Order {
                    role,
                    // Read again, so this grid books the fill itself.
                    filled: 0.0,
                    from_events: 0.0,
                    state: State::Unknown,
                    cancel: Cancel::No,
                    reading: false,
                    read_again: false,
                    ..order.clone()
                })
            })
            .collect();
        for order in taken {
            let role = order.role;
            let key = self.add(order);
            self.check(key, now, true);
            match role {
                Role::Stop(index) => self.levels[index].stops.push(key),
                Role::Market(Some(index)) => self.levels[index].markets.push(key),
                _ => {}
            }
        }
        true
    }

    /// The stops of a replaced grid go once every fill has one of its own. They stay while the
    /// position is larger than what this grid holds: they may be all that protects the rest.
    fn drop_leftovers(&mut self, view: &View<'_>) {
        let left: Vec<Key> = self
            .orders
            .iter()
            .filter(|(_, order)| order.role == Role::Leftover)
            .map(|(key, _)| *key)
            .collect();
        // A close on its way covers a fill only once it has filled: it can still be refused.
        let closing =
            self.any(|order| matches!(order.role, Role::Market(_)) && order.state != State::Ended);
        let wait = self.uncertain
            || self.stops_first_until.is_some()
            || closing
            || self.unprotected() != 0.0;
        for key in left {
            let order = &self.orders[&key];
            if order.state == State::Ended {
                let order = self.orders.remove(&key).expect("just listed");
                self.ended.push_back(order);
            } else if wait {
                continue;
            } else if !self.exceeded(view) {
                self.cancel(key);
            } else if order.state == State::Live && !self.told_leftover {
                let amount = order.amount;
                self.told_leftover = true;
                self.tell(format!(
                    "Your position is larger than what the grid holds, so a stop for {amount} that an older copy of the grid placed stays. Cancel it yourself if you don’t need it"
                ));
            }
        }
    }

    fn refuse_copy(&mut self, message: String) {
        self.copy_refused = Some(message.clone());
        self.halt(StopReason::RestoreRefused, message);
    }

    pub(crate) fn is_from_copy(&self) -> bool {
        self.from_copy
    }

    pub(crate) fn is_checked(&self) -> bool {
        !self.from_copy || self.checked
    }

    pub(crate) fn revision(&self) -> u32 {
        self.revision
    }

    pub(crate) fn key_of(&self, client_id: &str) -> Option<Key> {
        let mut orders = self.orders.iter();
        orders
            .find(|(_, order)| order.client_id.as_deref() == Some(client_id))
            .map(|(key, _)| *key)
    }

    /// Whether the grid sent this order, as far as it remembers.
    pub(crate) fn knows(&self, client_id: &str) -> bool {
        let orders = self.orders.values().chain(&self.ended);
        let mut ids = orders.filter_map(|order| order.client_id.as_deref());
        ids.any(|id| id == client_id)
    }

    /// Holds a grid taken up from a copy to the checks of a start, on the account as it is
    /// now: leverage, margin, smallest order and liquidation.
    pub(crate) fn allowed(&mut self, context: &PlanContext) -> Result<(), String> {
        if !self.from_copy || self.copy_refused.is_some() {
            return Ok(());
        }
        self.checked = true;
        // The grid's own orders still count against the account's limit here.
        let context = &PlanContext {
            open_orders_left: None,
            ..*context
        };
        let fits = plan(&self.params, context).and_then(|_| match self.plan.shift {
            0 => Ok(()),
            shift => moved(&self.params, context, &self.start, shift).map(|_| ()),
        });
        fits.map_err(|refusal: StartRefusal| {
            let message = format!(
                "Your account no longer allows this grid, so it can’t resume. {refusal} Its stops stay and its open levels are cancelled"
            );
            if self.mode == Mode::Paused && self.detail != message {
                self.halt(StopReason::RestoreRefused, message.clone());
            }
            message
        })
    }

    /// The server is letting the account go: cancels the levels as a pause does. The
    /// position and its stops stay. A grid that is ending keeps ending.
    pub(crate) fn suspend(&mut self, reason: StopReason, view: &View<'_>) -> Vec<Effect> {
        if self.mode == Mode::Running {
            self.mode = Mode::Paused;
            self.reason = Some(reason);
            self.detail.clear();
            self.moving = None;
        }
        self.step(view)
    }

    /// The server lost the right to trade here: pauses without sending anything, so levels may
    /// still rest and fill.
    pub(crate) fn freeze(&mut self, reason: StopReason) {
        if self.mode == Mode::Running {
            self.mode = Mode::Paused;
            self.reason = Some(reason);
            self.detail.clear();
        }
    }

    pub(crate) fn is_paused(&self) -> bool {
        self.mode == Mode::Paused
    }

    /// An order that can still trade, or a stop that is not yet confirmed, and that an answer
    /// may still settle.
    pub(crate) fn is_settling(&self) -> bool {
        self.any(|order| {
            order.state != State::Ended
                && !order.is_lost()
                && (!order.role.is_stop() || order.state != State::Live)
        })
    }

    /// The orders that can still trade: `None` for one the exchange never named.
    pub(crate) fn resting_ids(&self) -> Vec<Option<String>> {
        self.orders
            .values()
            .filter(|order| !order.role.is_stop() && order.state != State::Ended)
            .map(|order| order.id.clone())
            .collect()
    }

    // ---- user controls ----

    pub(crate) fn pause(&mut self, view: &View<'_>) -> Result<Vec<Effect>, String> {
        if self.mode != Mode::Running {
            return Err("The grid isn’t running".into());
        }
        self.mode = Mode::Paused;
        self.reason = Some(StopReason::User);
        self.detail.clear();
        self.moving = None;
        Ok(self.step(view))
    }

    /// Runs again once every order and the position have been read back and agree.
    pub(crate) fn resume(&mut self, view: &View<'_>) -> Result<Vec<Effect>, String> {
        if self.mode != Mode::Paused {
            return Err("The grid isn’t paused".into());
        }
        if let Some(refused) = &self.copy_refused {
            return Err(refused.clone());
        }
        if self.from_copy {
            self.allowed(&(view.context)()?)?;
        }
        self.mode = Mode::Running;
        self.ran = true;
        self.reason = None;
        self.detail.clear();
        for level in &mut self.levels {
            level.refusals = 0;
            level.retry_at = 0.0;
            level.stop_retries = 0;
            level.stop_failed = None;
            level.looked_again = false;
            level.replace_failed = false;
            level.close_due = false;
            level.close_retries = 0;
            level.cancel_closes = false;
        }
        for order in self.orders.values_mut() {
            order.lost_cancels = 0;
        }
        self.reconcile(view.now);
        Ok(self.step(view))
    }

    pub(crate) fn stop(&mut self, close: bool, view: &View<'_>) -> Result<Vec<Effect>, String> {
        match self.mode {
            Mode::Stopped => return Err("The grid has already stopped".into()),
            Mode::Stopping { close: ending } => {
                // Asked again: read once more whatever could not be settled.
                let lost = |order: &Order| order.state != State::Ended && order.is_lost();
                let keys: Vec<Key> = self
                    .orders
                    .iter()
                    .filter(|(_, order)| lost(order))
                    .map(|(key, _)| *key)
                    .collect();
                for key in keys {
                    self.check(key, view.now, true);
                }
                // Only a close proven not placed is ever tried again.
                if std::mem::take(&mut self.close_given_up) {
                    self.close_retries = 0;
                }
                if close && !ending {
                    self.end(true, StopReason::User);
                }
            }
            _ => self.end(close, StopReason::User),
        }
        Ok(self.step(view))
    }

    /// `settings` may change at any time, `replan` only while paused and empty.
    pub(crate) fn update(
        &mut self,
        settings: Settings,
        replan: Option<(GridParams, PlanContext, GridPlan)>,
        view: &View<'_>,
    ) -> Result<Vec<Effect>, String> {
        if !matches!(self.mode, Mode::Running | Mode::Paused) {
            return Err("The grid is stopping".into());
        }
        if let Some(refused) = &self.copy_refused {
            return Err(refused.clone());
        }
        if self.unanswered() {
            return Err(
                "The grid is waiting for the exchange to answer an order. Try again in a moment."
                    .into(),
            );
        }
        if let Some((params, context, plan)) = replan {
            if self.mode != Mode::Paused {
                return Err("Pause the grid before changing its range, size or loss limit".into());
            }
            if !self.flat() || !self.orders.is_empty() {
                return Err("The grid still holds a position or open orders. Its range, size and loss limit can change once it has none.".into());
            }
            self.params = params;
            self.market = context.market;
            self.fees = context.fees;
            self.levels = vec![Level::default(); plan.levels.len()];
            self.start = plan.clone();
            self.plan = plan;
            self.start_terms = context.terms();
            self.plan_terms = context.terms();
            self.moved_at = None;
        }
        self.settings = settings;
        self.revision += 1;
        Ok(self.step(view))
    }

    pub(crate) fn settings(&self) -> Settings {
        self.settings
    }

    // ---- events ----

    /// The feed was down, so fills may be missing.
    pub(crate) fn reconcile(&mut self, now: f64) {
        self.uncertain = true;
        self.outdate_positions();
        self.read_positions_at = now;
        self.mismatch_since = None;
        let keys: Vec<Key> = self
            .orders
            .iter()
            .filter(|(_, order)| !matches!(order.state, State::Sending | State::Ended))
            .map(|(key, _)| *key)
            .collect();
        for key in keys {
            self.check(key, now, true);
        }
    }

    pub(crate) fn fill(&mut self, fill: &Fill, now: f64) {
        if fill.symbol != self.symbol {
            return;
        }
        let named = |order: &Order| order.id.as_deref() == Some(&fill.order_id);
        if let Some((&key, _)) = self.orders.iter().find(|(_, order)| named(order)) {
            let order = self.orders.get_mut(&key).expect("just found");
            order.from_events += fill.amount;
            let total = order.from_events;
            self.filled(key, total, Some(fill.price), now);
        } else if !self.ended.iter().any(named) {
            // Its placement may not have been answered yet, or it is the user's own order.
            if self.strays.len() == KEPT_STRAY_FILLS {
                self.strays.pop_front();
            }
            self.strays.push_back(fill.clone());
        }
    }

    /// The account's open orders changed: `rows` are `(id, filled)`.
    pub(crate) fn rows(&mut self, filled: impl Fn(&str) -> Option<f64>, now: f64) {
        let seen: Vec<(Key, f64)> = self
            .orders
            .iter()
            .filter(|(_, order)| order.state != State::Ended)
            .filter_map(|(key, order)| Some((*key, filled(order.id.as_deref()?)?)))
            .collect();
        for (key, total) in seen {
            self.filled(key, total, None, now);
        }
    }

    /// Orders the venue no longer lists. A waiting stop is not always listed, so absence
    /// only asks for a read.
    pub(crate) fn unlisted(&mut self, ids: &[String], now: f64) {
        let keys: Vec<Key> = self
            .orders
            .iter()
            .filter(|(_, order)| {
                order.state == State::Live
                    && order.check_at.is_none()
                    && !order.reading
                    && order.cancel == Cancel::No
                    && order.id.as_ref().is_some_and(|id| ids.contains(id))
            })
            .map(|(key, _)| *key)
            .collect();
        for key in keys {
            self.check(key, now, true);
        }
        for order in self.orders.values_mut() {
            order.read_again |=
                order.reading && order.id.as_ref().is_some_and(|id| ids.contains(id));
        }
    }

    pub(crate) fn live_ids(&self) -> Vec<String> {
        self.orders
            .values()
            .filter(|order| order.state != State::Ended)
            .filter_map(|order| order.id.clone())
            .collect()
    }

    pub(crate) fn placed(&mut self, key: Key, answer: Placed, now: f64) {
        let Some(order) = self.orders.get(&key) else {
            return;
        };
        let (role, replaces) = (order.role, order.replaces);
        match answer {
            Placed::Accepted { id, stop, reason } => {
                let order = self.order(key);
                order.state = State::Live;
                // A stop for the whole position is answered with its client ID, which no
                // fill or row carries. A read gives the real one.
                match id.filter(|id| Some(id) != order.client_id.as_ref()) {
                    Some(id) => self.named(key, id, now),
                    None => self.check(key, now, true),
                }
                match role {
                    Role::Open(index) => self.level_accepted(index, stop, &reason, now),
                    Role::Market(_) => {
                        // It fills at once or not at all, so an answer without a fill is read.
                        if self.order(key).state == State::Live {
                            self.check(key, now, false);
                        }
                        self.outdate_positions();
                    }
                    Role::Stop(index) => self.levels[index].stop_retries = 0,
                    Role::Close(index) => self.levels[index].refusals = 0,
                    Role::Attached(_) | Role::Leftover => {}
                }
            }
            Placed::Failed { placement, reason } => {
                if placement == Placement::Unknown {
                    self.order(key).state = State::Unknown;
                    self.check(key, now, false);
                } else {
                    self.forget(key);
                }
                match role {
                    // It may rest or have filled. It is looked up first, and only if that finds
                    // nothing does the grid pause and say so. No other goes out meanwhile.
                    Role::Close(_)
                        if placement == Placement::Unknown && self.mode == Mode::Running => {}
                    Role::Open(index) | Role::Close(index) => {
                        self.level_failed(index, role, placement, &reason, now)
                    }
                    Role::Stop(index) if replaces => {
                        self.replacement_failed(index, placement, &reason, now)
                    }
                    Role::Stop(index) => self.stop_failed(index, placement, reason, now),
                    Role::Market(index) => self.market_failed(index, placement, &reason, now),
                    Role::Attached(_) | Role::Leftover => {}
                }
            }
        }
    }

    fn level_accepted(&mut self, index: usize, stop: StopLeg, reason: &str, now: f64) {
        if stop == StopLeg::Refused {
            // `attached_stop_absent`: cancel the level now, and `protect` stops whatever has
            // filled. Neither write waits for the other.
            let level = &mut self.levels[index];
            level.condemned = true;
            level.stop_refused = true;
            let action = self.refused(index, Placement::NotSent { retryable: true }, now);
            if let LevelAction::Pause(why) = action {
                self.halt(
                    why,
                    format!("The exchange refused a level’s stop: {reason}"),
                );
            }
            return;
        }
        self.expect_stop(index, now);
    }

    /// The level carries a stop that nothing has confirmed yet.
    fn expect_stop(&mut self, index: usize, now: f64) {
        let key = self.add(Order {
            role: Role::Attached(index),
            client_id: None,
            id: None,
            price: self.plan.stop_price,
            amount: self.plan.level_size,
            filled: 0.0,
            from_events: 0.0,
            state: State::Unknown,
            cancel: Cancel::No,
            checks: 0,
            lost_cancels: 0,
            check_at: None,
            reading: false,
            read_again: false,
            rested: false,
            whole_position: false,
            replaces: false,
        });
        self.levels[index].attached = Some(key);
        self.check(key, now, true);
    }

    fn refused(&mut self, index: usize, placement: Placement, now: f64) -> LevelAction {
        let level = &mut self.levels[index];
        level.refusals += 1;
        let action = level_placement(placement, level.refusals);
        level.retry_at = now
            + match action {
                LevelAction::RetryAfter { ms } => ms as f64,
                _ => POST_ONLY_RETRY_MS,
            };
        if action == LevelAction::WaitForMarket {
            level.refusals = 0;
        }
        action
    }

    fn level_failed(
        &mut self,
        index: usize,
        role: Role,
        placement: Placement,
        reason: &str,
        now: f64,
    ) {
        match self.refused(index, placement, now) {
            LevelAction::RetryAfter { .. } | LevelAction::WaitForMarket => {}
            LevelAction::Pause(why) | LevelAction::Stop(why) => {
                let what = if matches!(role, Role::Close(_)) {
                    "closing order"
                } else {
                    "level"
                };
                let result = if placement == Placement::Unknown {
                    "We couldn’t confirm"
                } else {
                    "The exchange didn’t accept"
                };
                let stays = match role {
                    Role::Close(_) => self.stop_stays(index),
                    _ => "",
                };
                self.halt(why, format!("{result} a grid {what}: {reason}{stays}"));
            }
        }
    }

    fn stop_failed(&mut self, index: usize, placement: Placement, reason: String, now: f64) {
        let bare = self.bare(index);
        // A full level's own live stop still covers a fill whose separate stop failed.
        let bare = if self.attached_covers(index) {
            Some(0.0)
        } else {
            bare
        };
        let level = &mut self.levels[index];
        match separate_stop(placement, level.stop_retries, bare) {
            StopAction::Retry => {
                level.stop_retries += 1;
                level.protect_at = now + PROTECTION_RETRY_MS;
            }
            StopAction::PauseUnconfirmed { look_up, warn } => {
                if !look_up {
                    level.stop_failed = Some(reason.clone());
                }
                let message = if warn {
                    format!("Your position may have no stop. We couldn’t confirm it: {reason}")
                } else {
                    format!("A separate stop wasn’t placed: {reason}")
                };
                self.halt(StopReason::StopUnconfirmed, message);
            }
            StopAction::CloseThenPause { size } => {
                level.stop_failed = Some(reason.clone());
                level.close_due = true;
                level.close_retries = 0;
                level.protect_at = 0.0;
                let message = format!(
                    "The exchange refused a stop, so {size} is being closed at market: {reason}"
                );
                self.halt(StopReason::StopUnconfirmed, message);
            }
        }
    }

    fn market_failed(
        &mut self,
        index: Option<usize>,
        placement: Placement,
        reason: &str,
        now: f64,
    ) {
        let closes_rest = self
            .orders
            .values()
            .any(|order| matches!(order.role, Role::Close(_)) && order.state != State::Ended);
        let retries = index.map_or(self.close_retries, |at| self.levels[at].close_retries);
        let action = market_close(placement, retries, closes_rest);
        let retry_at = now + PROTECTION_RETRY_MS;
        match (action, index) {
            (CloseAction::KeepStopsAndTellUser, Some(at)) => {
                self.levels[at].close_due = false;
                if placement != Placement::Unknown {
                    let size = self.bare(at).unwrap_or(self.levels[at].filled);
                    let stop = self.levels[at].stop_failed.clone().unwrap_or_default();
                    self.halt(
                        StopReason::StopUnconfirmed,
                        format!("{size} has no stop. Stop: {stop}. Close: {reason}"),
                    );
                    return;
                }
                self.halt(
                    StopReason::StopUnconfirmed,
                    format!("We couldn’t confirm the close. Check your position: {reason}"),
                );
            }
            (CloseAction::KeepStopsAndTellUser, None) => {
                self.close_given_up = placement != Placement::Unknown;
                self.tell(format!(
                    "The grid couldn’t close your position. Its stops stay. Check your position: {reason}"
                ));
            }
            (action, Some(at)) => {
                let level = &mut self.levels[at];
                level.close_retries += 1;
                level.protect_at = retry_at;
                level.cancel_closes |= action == CloseAction::CancelClosingLevelsThenRetry;
            }
            (action, None) => {
                self.close_retries += 1;
                self.close_retry_at = retry_at;
                self.close_after_closes = action == CloseAction::CancelClosingLevelsThenRetry;
            }
        }
    }

    pub(crate) fn cancelled(&mut self, key: Key, outcome: CancelOutcome, now: f64) {
        let Some(order) = self.orders.get_mut(&key) else {
            return;
        };
        if order.state == State::Ended {
            return;
        }
        let role = order.role;
        if outcome != CancelOutcome::Unconfirmed {
            order.cancel = Cancel::Answered;
            self.check(key, now, true);
            return;
        }
        order.cancel = Cancel::Lost;
        self.check(key, now, false);
        self.cancel_lost(key, role);
    }

    /// One that makes room for another closing order or stop is looked up and cancelled again
    /// first. The grid pauses and says so after a few in a row, or if the look-ups find nothing.
    fn cancel_lost(&mut self, key: Key, role: Role) {
        let makes_room = self.mode == Mode::Running
            && match role {
                Role::Close(index) => !self.levels[index].cancel_closes,
                Role::Stop(index) => self.covered(index),
                _ => false,
            };
        let order = self.order(key);
        order.lost_cancels += 1;
        let lost = order.lost_cancels;
        // Later look-ups wait longer: 1, 2, 4 and then 8 seconds.
        if let Some(at) = &mut order.check_at {
            let step = (lost as usize - 1).min(SETTLE_CHECKS_MS.len() - 1);
            *at += (SETTLE_CHECKS_MS[step] - SETTLE_CHECKS_MS[0]) as f64;
        }
        // Said once, however often it is tried again after that.
        if lost == LOST_CANCELS || (lost == 1 && !makes_room) {
            self.cancel_unconfirmed(role);
        }
    }

    /// The level's fill has a stop or a close for all of it.
    fn covered(&self, index: usize) -> bool {
        self.attached_covers(index) || self.bare(index) == Some(0.0)
    }

    /// Said with a closing order that could not be settled.
    fn stop_stays(&self, index: usize) -> &'static str {
        if self.held(index) != Some(0.0) && self.covered(index) {
            ". The level’s stop stays in place"
        } else {
            ""
        }
    }

    fn cancel_unconfirmed(&mut self, role: Role) {
        let closing = self.closing();
        match role {
            Role::Open(index) => {
                // After a part fill whose separate stop failed, its own stop still does nothing.
                let has_stop =
                    self.attached_live(index) && (self.full(index) || !self.stop_given_up(index));
                match level_cancel(CancelOutcome::Unconfirmed, closing, has_stop) {
                    CancelAction::Pause(why) => {
                        self.halt(why, "We couldn’t confirm that a level was cancelled".into())
                    }
                    CancelAction::PauseUnprotected => self.halt(
                        StopReason::StopUnconfirmed,
                        format!(
                            "The level at {} may still be open with no stop",
                            self.plan.levels[index].open
                        ),
                    ),
                    CancelAction::Ended | CancelAction::ReadOrder | CancelAction::KeepWatching => {}
                }
            }
            _ if closing => {}
            Role::Attached(_) | Role::Stop(_) | Role::Leftover => self.halt(
                StopReason::StopUnconfirmed,
                "We couldn’t confirm that an old stop was cancelled".into(),
            ),
            Role::Close(index) => self.halt(
                StopReason::UnknownOutcome,
                format!(
                    "We couldn’t confirm that a closing order was cancelled{}",
                    self.stop_stays(index)
                ),
            ),
            Role::Market(_) => self.halt(
                StopReason::UnknownOutcome,
                "We couldn’t confirm that a closing order was cancelled".into(),
            ),
        }
    }

    pub(crate) fn looked_up(&mut self, key: Key, found: Option<Found>, now: f64) {
        let Some(order) = self.orders.get_mut(&key) else {
            return;
        };
        order.reading = false;
        if order.state == State::Ended {
            return;
        }
        let Some(found) = found else {
            self.still_unsettled(key, now);
            return;
        };
        let (role, again) = (order.role, std::mem::take(&mut order.read_again));
        // A level's stop has no ID of its own until the level names it.
        if let (Role::Attached(index), None) = (role, &order.client_id) {
            let attached = found.attached.clone();
            if found.stop_client_id.is_some() {
                self.levels[index].stop_client_id = found.stop_client_id.clone();
            }
            if let Some(open) = self.levels[index].open {
                self.observe(open, found, now);
            }
            self.adopt_attached(key, &attached, now);
            return;
        }
        if let Role::Open(index) = role
            && self.levels[index].attached.is_none()
            && !self.levels[index].stop_refused
        {
            // Its placement was never answered. The stop is expected before the fill is
            // booked, so a level that has already ended still gets its stop read.
            self.expect_stop(index, now);
        }
        self.observe(key, found, now);
        if again && self.order(key).state == State::Live && self.order(key).check_at.is_none() {
            self.check(key, now, true);
        }
    }

    fn adopt_attached(&mut self, key: Key, rows: &[AttachedRow], now: f64) {
        let (half, tick) = (self.market.amount_step / 2.0, self.market.price_tick);
        let Some(order) = self.orders.get_mut(&key) else {
            return;
        };
        if order.state == State::Ended {
            return;
        }
        let ours = rows.iter().find(|row| {
            (row.price - order.price).abs() < tick / 2.0
                && (row.amount - order.amount).abs() < half
                && row.client_order_id.is_some()
                && !row.id.is_empty()
        });
        let Some(row) = ours else {
            let (Role::Attached(index), last) =
                (order.role, next_settle_check(order.checks).is_none())
            else {
                return;
            };
            // The list drops a stop once its level has filled, and may never show one. Its
            // own client ID still finds it.
            if (last || self.level_state(index) == LevelState::Ended)
                && let Some(client_id) = self.levels[index].stop_client_id.take()
            {
                // One read more, not a new round of them.
                let order = self.order(key);
                order.client_id = Some(client_id);
                order.check_at = Some(now);
                return;
            }
            self.still_unsettled(key, now);
            return;
        };
        order.client_id = row.client_order_id.clone();
        order.state = State::Live;
        order.check_at = None;
        let Role::Attached(index) = order.role else {
            return;
        };
        self.levels[index].refusals = 0;
        self.named(key, row.id.clone(), now);
        if self.level_state(index) == LevelState::Ended && self.order(key).state == State::Live {
            // The level only proves that its stop was placed. Read the stop itself.
            self.order(key).state = State::Unknown;
            self.check(key, now, true);
        }
    }

    fn observe(&mut self, key: Key, found: Found, now: f64) {
        self.named(key, found.id, now);
        self.filled(key, found.filled, None, now);
        let Some(order) = self.orders.get_mut(&key) else {
            return;
        };
        if order.state == State::Ended {
            return;
        }
        match (found.status, order.cancel) {
            (Status::Ended, _) => self.ended(key, now),
            // The read is older than the cancel it should show.
            (Status::Open, Cancel::Answered) => self.still_unsettled(key, now),
            (Status::Open, cancel) => {
                order.rested = true;
                order.state = State::Live;
                order.check_at = None;
                order.checks = 0;
                if cancel == Cancel::Lost {
                    // Proven still open, so cancelling again is not a blind resend.
                    order.cancel = Cancel::No;
                }
            }
        }
    }

    fn still_unsettled(&mut self, key: Key, now: f64) {
        let order = self.order(key);
        let next = next_settle_check(order.checks);
        order.checks += 1;
        order.check_at = next.map(|ms| now + ms as f64);
        if next.is_some() {
            return;
        }
        let (role, state, cancel, checks) = (order.role, order.state, order.cancel, order.checks);
        if cancel == Cancel::Answered {
            self.order(key).cancel = Cancel::Lost;
            self.cancel_unconfirmed(role);
            return;
        }
        match role {
            Role::Attached(index) => {
                let filled = self.levels[index].filled;
                if let AttachedStop::CancelLevelAndPause { warn } =
                    attached_stop_unconfirmed(checks, Some(filled))
                {
                    self.order(key).state = State::Unknown;
                    self.levels[index].condemned = true;
                    if self.levels[index].looked_again {
                        // The user knows from the first time.
                        return;
                    }
                    let open = self.plan.levels[index].open;
                    self.halt(
                        StopReason::StopUnconfirmed,
                        if warn {
                            format!(
                                "{filled} of your position may have no stop: we couldn’t find the one for the level at {open}"
                            )
                        } else {
                            format!("We couldn’t find the stop for the level at {open}")
                        },
                    );
                }
            }
            Role::Close(index) => self.halt(
                StopReason::UnknownOutcome,
                format!(
                    "We couldn’t find one of the grid’s closing orders. It could still arrive, so no other was sent{}",
                    self.stop_stays(index)
                ),
            ),
            _ => {
                let why = if role.is_stop() {
                    StopReason::StopUnconfirmed
                } else {
                    StopReason::UnknownOutcome
                };
                self.halt(
                    why,
                    match state {
                        State::Live => "We couldn’t read one of the grid’s orders".into(),
                        _ => "We couldn’t confirm one of the grid’s orders".to_owned(),
                    },
                );
            }
        }
    }

    pub(crate) fn positions_read(&mut self, ok: bool, now: f64) {
        self.reading_positions = false;
        self.positions_fresh = ok && !self.read_outdated;
        if ok {
            self.read_positions_at = now;
        } else {
            self.read_positions_at = now + POSITION_REREAD_MS;
        }
    }

    // ---- records ----

    fn order(&mut self, key: Key) -> &mut Order {
        self.orders.get_mut(&key).expect("the caller holds its key")
    }

    fn add(&mut self, order: Order) -> Key {
        let key = self.next_key;
        self.next_key += 1;
        self.orders.insert(key, order);
        key
    }

    /// Reads the order now, or first after a second for one whose answer was lost.
    fn check(&mut self, key: Key, now: f64, at_once: bool) {
        let order = self.order(key);
        order.checks = usize::from(!at_once);
        order.check_at = Some(if at_once {
            now
        } else {
            now + SETTLE_CHECKS_MS[0] as f64
        });
    }

    /// An order proven never placed.
    fn forget(&mut self, key: Key) {
        self.orders.remove(&key);
        for level in &mut self.levels {
            for slot in [&mut level.open, &mut level.attached] {
                if *slot == Some(key) {
                    *slot = None;
                }
            }
            for list in [&mut level.stops, &mut level.closes, &mut level.markets] {
                list.retain(|other| *other != key);
            }
        }
    }

    fn named(&mut self, key: Key, id: String, now: f64) {
        let order = self.order(key);
        if order.id.is_some() {
            return;
        }
        order.id = Some(id.clone());
        let (mine, others): (Vec<_>, Vec<_>) =
            self.strays.drain(..).partition(|fill| fill.order_id == id);
        self.strays = others.into();
        for fill in mine {
            self.fill(&fill, now);
        }
    }

    /// `total` is the order's whole fill so far. Without a price it is booked at the
    /// order's own, which is what a resting limit fills at.
    fn filled(&mut self, key: Key, total: f64, price: Option<f64>, now: f64) {
        let half = self.market.amount_step / 2.0;
        let held = self.ledger.size;
        let order = self.order(key);
        // One for the whole position closes what was opened after it was sent, too. Beyond
        // that it closed the user's own part.
        let most = if order.whole_position {
            order.amount.max(order.filled + held)
        } else {
            order.amount
        };
        let total = total.min(most);
        let amount = total - order.filled;
        if amount < half {
            return;
        }
        order.filled = total;
        let whole = most - total < half;
        let (role, price) = (order.role, price.unwrap_or(order.price));
        self.outdate_positions();
        match role {
            Role::Open(index) => {
                self.ledger.open(price, amount, self.fees.maker);
                self.levels[index].filled += amount;
                self.moving = None;
            }
            Role::Close(index) => {
                self.ledger.close(price, amount, self.fees.maker);
                self.levels[index].closed += amount;
            }
            Role::Attached(index) | Role::Stop(index) => {
                self.ledger.close(price, amount, self.fees.taker);
                // Reduce-only at the level's full size, so it can close other levels' fills.
                self.share_close(Some(index), amount);
                self.end(true, StopReason::MaxLoss);
            }
            Role::Market(index) => {
                self.ledger.close(price, amount, self.fees.taker);
                self.share_close(index, amount);
            }
            // Not this plan's stop price, so it says nothing about this grid's loss limit.
            Role::Leftover => {
                self.ledger.close(price, amount, self.fees.taker);
                self.share_close(None, amount);
            }
        }
        if whole {
            self.ended(key, now);
        }
    }

    /// Counts a market close against the level it was for, then against any other fill.
    fn share_close(&mut self, first: Option<usize>, mut amount: f64) {
        for index in first.into_iter().chain(0..self.levels.len()) {
            let level = &mut self.levels[index];
            let part = amount.min((level.filled - level.closed).max(0.0));
            level.closed += part;
            amount -= part;
        }
    }

    fn ended(&mut self, key: Key, now: f64) {
        let order = self.order(key);
        order.state = State::Ended;
        order.check_at = None;
        let (role, unfilled) = (order.role, order.filled == 0.0);
        if let (Role::Market(index), true) = (role, unfilled) {
            // Counted as a try, so a close that never fills is not sent for ever.
            let retry = Placement::NotSent { retryable: true };
            self.market_failed(index, retry, "it didn’t fill", now);
        }
        let Role::Open(index) = role else {
            return;
        };
        let Some(attached) = self.levels[index].attached else {
            return;
        };
        if self.order(attached).state == State::Ended {
            return;
        }
        if unfilled {
            // The venue removes a waiting stop with its level (step 1, run 1).
            self.order(attached).state = State::Ended;
            self.order(attached).check_at = None;
        } else {
            // Live if the level filled completely. A cancelled remainder took it away.
            self.order(attached).state = State::Unknown;
            self.check(attached, now, true);
        }
    }

    fn tell(&mut self, message: String) {
        self.effects.push(Effect::Tell { message });
    }

    /// Pauses, keeping the position and its stops. A grid already ending keeps ending.
    fn halt(&mut self, reason: StopReason, message: String) {
        self.moving = None;
        if self.mode == Mode::Running {
            self.mode = Mode::Paused;
            self.reason = Some(reason);
            self.detail = message.clone();
        } else if self.mode == Mode::Paused
            && (reason == StopReason::StopUnconfirmed
                || (reason == StopReason::RestoreRefused
                    && self.reason != Some(StopReason::StopUnconfirmed))
                || (reason == StopReason::PositionMismatch
                    && self.reason == Some(StopReason::ServerRestart)))
        {
            // The user must see a missing stop before any earlier reason, and what a restore
            // found before the restart itself.
            self.reason = Some(reason);
            self.detail = message.clone();
        }
        self.tell(message);
    }

    fn end(&mut self, close: bool, reason: StopReason) {
        if matches!(self.mode, Mode::Stopping { close: true } | Mode::Stopped) {
            return;
        }
        self.mode = Mode::Stopping { close };
        self.reason = Some(reason);
        self.moving = None;
        self.outdate_positions();
        self.close_retries = 0;
        self.close_given_up = false;
    }

    // ---- facts ----

    fn closing(&self) -> bool {
        self.mode == Mode::Stopping { close: true }
    }

    fn flat(&self) -> bool {
        self.ledger.size < self.market.amount_step / 2.0
    }

    fn any(&self, test: impl FnMut(&Order) -> bool) -> bool {
        self.orders.values().any(test)
    }

    /// An opening, closing or market order that is not confirmed ended.
    fn rests(&self) -> bool {
        self.any(|order| !order.role.is_stop() && order.state != State::Ended)
    }

    /// A command without an answer, or an order whose state is not known.
    fn unanswered(&self) -> bool {
        self.any(|order| {
            order.state != State::Ended
                && (order.state != State::Live || order.cancel != Cancel::No)
        })
    }

    fn attached_live(&self, index: usize) -> bool {
        self.levels[index]
            .attached
            .is_some_and(|key| self.orders[&key].state == State::Live)
    }

    /// The level's own stop is confirmed gone, or never went with it.
    fn attached_gone(&self, index: usize) -> bool {
        let level = &self.levels[index];
        match level.attached {
            Some(key) => self.orders[&key].state == State::Ended,
            None => level.stop_refused,
        }
    }

    /// A separate stop was refused, or could not be confirmed.
    fn stop_given_up(&self, index: usize) -> bool {
        let level = &self.levels[index];
        level.stop_failed.is_some() || level.stops.iter().any(|key| self.orders[key].is_lost())
    }

    /// The level's opening order has traded its whole amount.
    fn full(&self, index: usize) -> bool {
        let level = &self.levels[index];
        level.open.is_some_and(|key| {
            level.filled >= self.orders[&key].amount - self.market.amount_step / 2.0
        })
    }

    /// Hyperliquid lists a level's own stop as open from the start, but it does nothing until
    /// the level has filled completely, and goes with a cancelled remainder (live, 2026-12-28).
    fn attached_covers(&self, index: usize) -> bool {
        self.attached_live(index) && self.full(index)
    }

    fn level_state(&self, index: usize) -> LevelState {
        match self.levels[index].open.map(|key| self.orders[&key].state) {
            None | Some(State::Ended) => LevelState::Ended,
            Some(State::Live) => LevelState::Resting,
            Some(State::Sending | State::Unknown) => LevelState::Unknown,
        }
    }

    /// The part of a level's fill that no separate stop and no close covers.
    fn bare(&self, index: usize) -> Option<f64> {
        let level = &self.levels[index];
        // Whatever the level fills next is part of the position too.
        if !self.shared
            && level.stops.iter().any(|key| {
                let stop = &self.orders[key];
                stop.whole_position && stop.state == State::Live
            })
        {
            return Some(0.0);
        }
        let stops: f64 = level
            .stops
            .iter()
            .map(|key| &self.orders[key])
            // One for the whole position is on its way out once the user shares it.
            .filter(|order| order.state == State::Live && !(order.whole_position && self.shared))
            // Nor does one that is being cancelled for another.
            .filter(|order| order.cancel == Cancel::No)
            .map(|order| (order.amount - order.filled).max(0.0))
            .sum();
        // A close counts from the moment it is sent. One for everything covers every level.
        if self.any(|order| order.role == Role::Market(None) && order.state != State::Ended) {
            return Some(0.0);
        }
        let closing: f64 = level
            .markets
            .iter()
            .map(|key| &self.orders[key])
            .filter(|order| order.state != State::Ended)
            .map(|order| order.amount - order.filled)
            .sum();
        uncovered(
            level.filled,
            level.closed + stops + closing,
            self.market.amount_step,
        )
    }

    fn held(&self, index: usize) -> Option<f64> {
        let level = &self.levels[index];
        uncovered(level.filled, level.closed, self.market.amount_step)
    }

    fn protection(&self, index: usize, state: State) -> bool {
        let level = &self.levels[index];
        level
            .stops
            .iter()
            .chain(&level.markets)
            .any(|key| self.orders[key].state == state)
    }

    /// Whole lots within both the grid's inventory and the live position, rounded down: a
    /// reduce-only order never takes a lot that is not there.
    fn closable(&self, wanted: f64, live: f64) -> f64 {
        to_step(
            wanted.min(self.ledger.size).min(live).max(0.0),
            self.market.amount_step,
            Round::Down,
        )
    }

    fn least(&self, price: f64) -> f64 {
        let market = &self.market;
        let least = market
            .min_amount
            .max(market.min_notional / (price * market.contract_size));
        to_step(least, market.amount_step, Round::Up).max(market.amount_step)
    }

    /// A stop of this size could be accepted and then refused when it fires.
    fn too_small(&self, amount: f64) -> bool {
        let price = stop_fill_price(self.params.side, self.plan.stop_price);
        amount < self.least(price) - self.market.amount_step / 2.0
    }

    fn exceeded(&self, view: &View<'_>) -> bool {
        view.live - self.ledger.size >= self.market.amount_step / 2.0
    }

    /// No stop can cover this: its own would be too small, and one for the whole position
    /// would close the user's part.
    fn cannot_stop(&self, bare: Option<f64>) -> bool {
        self.shared && bare.is_some_and(|bare| self.too_small(bare))
    }

    fn sides(&self) -> (OrderSide, OrderSide) {
        match self.params.side {
            GridSide::Long => (OrderSide::Buy, OrderSide::Sell),
            GridSide::Short => (OrderSide::Sell, OrderSide::Buy),
        }
    }

    // ---- decisions ----

    pub(crate) fn step(&mut self, view: &View<'_>) -> Vec<Effect> {
        self.writes_at = 0.0;
        if self.mode != Mode::Stopped {
            self.run_checks(view.now);
            self.check_limits(view);
            self.check_position(view);
            // The most without a stop goes first (lead, 2026-12-30).
            let mut waiting: Vec<(usize, f64)> = (0..self.levels.len())
                .map(|index| (index, self.uncovered_part(index)))
                .collect();
            waiting.sort_by(|(_, one), (_, other)| other.total_cmp(one));
            for (index, _) in waiting {
                self.protect(index, view);
                self.drop_shared_stops(index);
                if self.stops_first_until.is_none() {
                    self.cancel_level(index, view);
                }
            }
            if self.stops_first_until.is_some() && !self.stops_first(view.now) {
                let late = self
                    .stops_first_until
                    .take()
                    .is_some_and(|at| view.now >= at);
                for index in 0..self.levels.len() {
                    // What was not found is warned about from here on.
                    self.protect(index, view);
                    // The filled part has no working stop to lose, and must not grow.
                    if late && self.levels[index].filled > 0.0 && !self.full(index) {
                        self.levels[index].condemned = true;
                        self.cancel_open(index);
                    }
                    self.cancel_level(index, view);
                }
                let bare = self.unprotected();
                if late && bare > 0.0 {
                    self.tell(format!(
                        "{bare} of the grid’s position has no stop yet. The grid is still waiting for one"
                    ));
                }
            }
            // Opening orders go first: only they can add to the position.
            // The stop that has stood longest is tidied up first, so that none is left behind.
            let mut standing: Vec<usize> = (0..self.levels.len()).collect();
            let since = |index: &usize| self.levels[*index].stop_rests_until;
            standing.sort_by(|a, b| since(a).total_cmp(&since(b)));
            for index in standing {
                if self.stops_first_until.is_none() {
                    self.cancel_closes(index);
                }
                self.fit_stops(index, view);
                self.merge_stops(index, view);
                self.clear(index, view.live);
            }
            self.drop_leftovers(view);
            if self.closing() {
                self.close_all(view);
            } else if self.mode == Mode::Running && !self.uncertain {
                // The one that has waited longest goes first, so that none is left behind.
                let mut waiting: Vec<usize> = (0..self.levels.len()).collect();
                let since = |index: &usize| self.levels[*index].close_rests_until;
                waiting.sort_by(|a, b| since(a).total_cmp(&since(b)));
                for index in waiting {
                    self.place_close(index, view);
                }
                self.move_range(view);
                self.place_open(view);
            }
            self.finish(view);
        }
        view.writes.spend(self.unsent(), view.now);
        std::mem::take(&mut self.effects)
    }

    /// A part fill has no working stop while no server runs. So a restored grid reads every
    /// level and stops what filled before it cancels any of them (lead, 2026-12-29). It does
    /// not wait for a stop that cannot come, nor in a loss close.
    fn stops_first(&self, now: f64) -> bool {
        if self.closing() || self.stops_first_until.is_none_or(|until| now >= until) {
            return false;
        }
        (0..self.levels.len()).any(|index| {
            let level = &self.levels[index];
            if level.open.is_some_and(|key| self.orders[&key].being_read()) {
                return true;
            }
            let bare = self.bare(index);
            let own_lost = self.full(index)
                && level
                    .attached
                    .is_some_and(|key| self.orders[&key].is_lost());
            bare != Some(0.0)
                && !self.attached_covers(index)
                && !own_lost
                && !self.stop_given_up(index)
                && !self.cannot_stop(bare)
        })
    }

    fn run_checks(&mut self, now: f64) {
        let due: Vec<Key> = self
            .orders
            .iter()
            .filter(|(_, order)| !order.reading && order.check_at.is_some_and(|at| at <= now))
            .map(|(key, _)| *key)
            .collect();
        for key in due {
            let order = &self.orders[&key];
            let client_id = match (&order.client_id, order.role) {
                (Some(id), _) => Some(id.clone()),
                (None, Role::Attached(index)) => self.levels[index]
                    .open
                    .and_then(|open| self.orders[&open].client_id.clone()),
                _ => None,
            };
            let order = self.order(key);
            order.check_at = None;
            if let Some(client_id) = client_id {
                order.reading = true;
                self.effects.push(Effect::LookUp { key, client_id });
            }
        }
        if self.uncertain
            && !self.positions_fresh
            && !self.reading_positions
            && self.read_positions_at <= now
        {
            self.read_positions();
        }
    }

    fn outdate_positions(&mut self) {
        self.positions_fresh = false;
        self.read_outdated = true;
    }

    fn read_positions(&mut self) {
        self.reading_positions = true;
        self.read_outdated = false;
        self.effects.push(Effect::ReadPositions);
    }

    fn check_limits(&mut self, view: &View<'_>) {
        // A refused copy may carry another loss limit or duration than the trader's own.
        if self.copy_refused.is_some() {
            return;
        }
        // While fills may be missing the venue's own stops are the protection.
        if let Some(quote) = view.quote
            && quote.mark > 0.0
            && !self.uncertain
            && self.ledger.total(quote.mark) <= -self.params.max_loss
        {
            self.end(true, StopReason::MaxLoss);
        }
        if let Some(duration) = self.settings.duration_ms
            && view.now >= self.started_at + duration
            && matches!(self.mode, Mode::Running | Mode::Paused)
        {
            self.end(
                self.settings.on_duration == OnDuration::Close,
                StopReason::Duration,
            );
        }
    }

    fn check_position(&mut self, view: &View<'_>) {
        let half = self.market.amount_step / 2.0;
        let agrees = (view.live - self.ledger.size).abs() < half;
        let larger = self.exceeded(view);
        self.shared &= larger;
        if self.uncertain {
            let reading = self.any(|order| order.reading || order.check_at.is_some());
            if reading || !self.positions_fresh {
                return;
            }
            self.uncertain = false;
            if agrees {
                return;
            }
            self.shared = larger;
            self.mismatch(view.live);
            return;
        }
        if agrees {
            self.mismatch_since = None;
            return;
        }
        // Which stop may protect what is held depends on this, so a paused grid checks too.
        let whole = self.any(|order| order.whole_position && order.state == State::Live);
        if self.mode != Mode::Running && !self.closing() && self.flat() && !whole {
            return;
        }
        let since = *self.mismatch_since.get_or_insert(view.now);
        if view.now < since + POSITION_GRACE_MS || self.reading_positions {
            return;
        }
        if !self.positions_fresh {
            if self.read_positions_at <= view.now {
                self.read_positions();
            }
        } else {
            self.shared = larger;
            if self.mode == Mode::Running {
                self.mismatch(view.live);
            }
        }
    }

    fn mismatch(&mut self, live: f64) {
        let held = to_step(self.ledger.size, self.market.amount_step, Round::Nearest);
        self.halt(
            StopReason::PositionMismatch,
            format!("Your position ({live}) doesn’t match what the grid holds ({held})"),
        );
    }

    /// Gives every fill without a live stop one of its own.
    fn protect(&mut self, index: usize, view: &View<'_>) {
        if self.closing() {
            return;
        }
        let bare = self.bare(index);
        if !self.attached_gone(index) {
            // Its own stop does nothing for a part fill, so that part gets a separate one. The
            // level may go on filling: once it is full its own stop takes over.
            if self.levels[index].filled > 0.0 && !self.full(index) && bare != Some(0.0) {
                self.stop_separately(index, bare, view);
                self.levels[index].condemned |= self.levels[index].stop_failed.is_some();
            }
            self.replace_whole(index, bare, view);
            return;
        }
        match stop_gone(self.level_state(index), bare) {
            MissingStop::ConfirmedCancel => {}
            MissingStop::CancelUnprotectedLevel => {
                if !self.levels[index].condemned {
                    self.levels[index].condemned = true;
                    let open = self.plan.levels[index].open;
                    self.tell(format!(
                        "The level at {open} lost its stop, so it is being cancelled"
                    ));
                }
            }
            MissingStop::PlaceStop | MissingStop::PlaceStopThenCancelLevel => {
                self.stop_separately(index, bare, view);
                // A stop that cannot be placed must not keep the bare remainder resting.
                self.levels[index].condemned |= self.levels[index].stop_failed.is_some();
            }
        }
    }

    /// A stop for the whole position would close what the user added. One of the grid's own
    /// size replaces it first, where that can work.
    fn drop_shared_stops(&mut self, index: usize) {
        if !self.shared || self.closing() {
            return;
        }
        let bare = self.bare(index);
        if bare == Some(0.0) || self.cannot_stop(self.stop_size(index, bare)) {
            for key in self.levels[index].stops.clone() {
                if self.orders[&key].whole_position {
                    self.cancel(key);
                }
            }
        }
    }

    /// A full level whose own stop was never confirmed, and that only a stop for the whole
    /// position covers. That one would also close what the user added, so once a last read
    /// does not find the level's own, one of the grid's size replaces it. An extra stop is
    /// better than none (lead, 2026-12-28).
    fn replace_whole(&mut self, index: usize, bare: Option<f64>, view: &View<'_>) {
        let size = self.stop_size(index, bare);
        let (Some(size), Some(attached)) = (size, self.levels[index].attached) else {
            return;
        };
        let whole = self.levels[index].stops.iter().any(|key| {
            let stop = &self.orders[key];
            stop.whole_position && stop.state == State::Live
        });
        if !self.shared
            || self.uncertain
            || !whole
            || size == 0.0
            || !self.full(index)
            || self.attached_live(index)
            || self.orders[&attached].being_read()
        {
            return;
        }
        if self.cannot_stop(Some(size)) {
            // `drop_shared_stops` removes the one for the whole position.
            self.tell_bare(index);
        } else if !std::mem::replace(&mut self.levels[index].looked_again, true) {
            // One read more, not a new round of them.
            self.order(attached).check_at = Some(view.now);
            self.run_checks(view.now);
        } else {
            self.replace_stop(index, size, view);
        }
    }

    /// While the user shares the position, a stop for more than the level still holds would
    /// close part of theirs. The smallest that covers it stays. One of the right size goes in
    /// first, and the larger one goes once that is live (lead, 2026-12-28).
    fn fit_stops(&mut self, index: usize, view: &View<'_>) {
        // While fills may be missing, what the level holds is not known.
        if !self.shared || self.closing() || self.uncertain {
            return;
        }
        let Some(held) = self.held(index).filter(|held| *held > 0.0) else {
            return;
        };
        let level = &self.levels[index];
        let open = |key: &Key| self.orders[key].state != State::Ended;
        if level.markets.iter().any(open) {
            return;
        }
        let half = self.market.amount_step / 2.0;
        let own = level.attached.filter(|_| self.attached_covers(index));
        // The level's own comes first, so it is the one kept of two that are the same size.
        let live: Vec<(Key, f64)> = own
            .iter()
            .chain(&level.stops)
            .map(|key| (*key, &self.orders[key]))
            .filter(|(_, stop)| stop.state == State::Live && stop.cancel == Cancel::No)
            .filter(|(_, stop)| !stop.whole_position)
            .map(|(key, stop)| (key, stop.amount - stop.filled))
            .collect();
        if live.iter().map(|(_, size)| size).sum::<f64>() < held + half {
            return;
        }
        let kept = live
            .iter()
            .filter(|(_, size)| *size > held - half)
            .min_by(|(_, one), (_, other)| one.total_cmp(other))
            .copied();
        if let Some((kept, size)) = kept {
            for (key, _) in live {
                if key != kept {
                    self.cancel(key);
                }
            }
            if size < held + half {
                return;
            }
        }
        if self.too_small(held) {
            self.tell_too_large(index, "That is too small for a stop of its own.");
        } else {
            self.replace_stop(index, held, view);
        }
    }

    /// The size of the level's next separate stop: all it still holds, so that this one can take
    /// over from the others. While part of it is being closed at market, only the bare part.
    fn stop_size(&self, index: usize, bare: Option<f64>) -> Option<f64> {
        let open = |key: &Key| self.orders[key].state != State::Ended;
        if bare == Some(0.0) || self.levels[index].markets.iter().any(open) {
            return bare;
        }
        bare.and(self.held(index))
    }

    /// The commands this step has decided on so far.
    fn unsent(&self) -> usize {
        let writes =
            |effect: &&Effect| matches!(effect, Effect::Place { .. } | Effect::Cancel { .. });
        self.effects.iter().filter(writes).count()
    }

    /// Whether one more command may go while `kept` stay for others, or it waits its turn.
    fn may_send(&mut self, kept: usize, view: &View<'_>) -> bool {
        let at = view.writes.ready_at(self.unsent() + 1 + kept, view.now);
        if at <= view.now {
            return true;
        }
        if self.writes_at == 0.0 || at < self.writes_at {
            self.writes_at = at;
        }
        false
    }

    /// Tidying up stops and moving closing orders leave one command for each level, so a fill
    /// without a stop never waits behind them.
    fn may_tidy(&mut self, view: &View<'_>) -> bool {
        self.may_send(self.levels.len(), view)
    }

    /// What of the level has no working stop.
    fn uncovered_part(&self, index: usize) -> f64 {
        if self.attached_covers(index) {
            return 0.0;
        }
        let level = &self.levels[index];
        self.bare(index).unwrap_or(level.filled - level.closed)
    }

    /// Whether a larger stop must wait, as the level has one for part of its fill. It does not
    /// wait once anything of the level is about to be cancelled, or its own stop is gone.
    fn stop_paced(&mut self, index: usize, view: &View<'_>) -> bool {
        let level = &self.levels[index];
        let live = |key: &Key| {
            let stop = &self.orders[key];
            stop.state == State::Live && stop.cancel == Cancel::No
        };
        let may_wait = self.mode == Mode::Running
            && !level.condemned
            && !self.attached_gone(index)
            && level.stops.iter().any(live);
        may_wait && (view.now < level.stop_rests_until || !self.may_send(0, view))
    }

    /// Leaves the level with one separate stop. The old ones go only once one that covers all
    /// the level holds is live, so it is never without (lead, 2026-12-30).
    fn merge_stops(&mut self, index: usize, view: &View<'_>) {
        if self.closing() || self.uncertain || self.attached_covers(index) {
            return;
        }
        let Some(held) = self.held(index).filter(|held| *held > 0.0) else {
            return;
        };
        let mut live: Vec<(Key, f64)> = self.levels[index]
            .stops
            .iter()
            .map(|key| (*key, &self.orders[key]))
            .filter(|(_, stop)| stop.state == State::Live && stop.cancel == Cancel::No)
            .filter(|(_, stop)| !stop.whole_position)
            .map(|(key, stop)| (key, stop.amount - stop.filled))
            .collect();
        if live.len() < 2 {
            return;
        }
        let half = self.market.amount_step / 2.0;
        live.sort_by(|(_, one), (_, other)| one.total_cmp(other));
        // The smallest that covers it all stays. If the level filled on while the last one was
        // sent it takes more than one, and a stop goes only if the others cover it without it.
        let covers = |size: f64| size > held - half;
        let kept = live.iter().position(|(_, size)| covers(*size));
        let mut rest: f64 = live.iter().map(|(_, size)| size).sum();
        let mut left = live.len();
        for (at, (key, size)) in live.into_iter().enumerate() {
            if kept.map_or(!covers(rest - size), |kept| kept == at) {
                continue;
            }
            let may = if left > MOST_STOPS {
                self.may_send(0, view)
            } else {
                self.may_tidy(view)
            };
            if !may {
                return;
            }
            self.cancel(key);
            rest -= size;
            left -= 1;
        }
        if kept.is_some() {
            return;
        }
        if self.bare(index) == Some(0.0)
            && self.mode == Mode::Running
            && view.now >= self.stops_paced_until
            && self.may_tidy(view)
            && !self.stop_paced(index, view)
            && !self.too_small(held)
        {
            self.stops_paced_until = view.now + STOP_PACE_MS;
            self.replace_stop(index, held, view);
        }
    }

    fn replace_stop(&mut self, index: usize, size: f64, view: &View<'_>) {
        // One that has no answer may be live, so no second one is sent.
        if self.levels[index].replace_failed
            || view.now < self.levels[index].protect_at
            || self.protection(index, State::Sending)
            || self.protection(index, State::Unknown)
        {
            return;
        }
        let key = self.send(Role::Stop(index), self.plan.stop_price, size, view);
        self.order(key).replaces = true;
        self.stop_sent(index, key, view.now);
    }

    fn stop_sent(&mut self, index: usize, key: Key, now: f64) {
        let level = &mut self.levels[index];
        level.stops.push(key);
        level.stop_rests_until = now + STOP_RESTS_MS;
    }

    /// The old stops stay, so nothing is closed and nothing more is paused.
    fn replacement_failed(&mut self, index: usize, placement: Placement, reason: &str, now: f64) {
        let level = &mut self.levels[index];
        match separate_stop(placement, level.stop_retries, Some(0.0)) {
            StopAction::Retry => {
                level.stop_retries += 1;
                level.protect_at = now + PROTECTION_RETRY_MS;
            }
            // Its look-ups say whether it is there.
            StopAction::PauseUnconfirmed { look_up: true, .. } => {}
            _ => {
                level.replace_failed = true;
                let held = self.held(index).unwrap_or(0.0) + self.market.amount_step / 2.0;
                let larger = |key: &Key| {
                    let stop = &self.orders[key];
                    stop.state == State::Live && (stop.whole_position || stop.amount > held)
                };
                let level = &self.levels[index];
                if !self.shared || !level.attached.iter().chain(&level.stops).any(larger) {
                    // Several stops that together fit the level do no harm.
                    return;
                }
                self.tell_too_large(index, &format!("A smaller stop wasn’t placed: {reason}"));
            }
        }
    }

    fn tell_too_large(&mut self, index: usize, why: &str) {
        if !std::mem::replace(&mut self.levels[index].told_too_large, true) {
            let held = self.held(index).unwrap_or(self.levels[index].filled);
            self.tell(format!(
                "One of the grid’s stops is for more than the {held} it protects, so it can also close part of what you added. {why}"
            ));
        }
    }

    /// What the grid holds that no stop or close covers, over all its levels.
    fn unprotected(&self) -> f64 {
        let bare = (0..self.levels.len())
            .map(|index| self.uncovered_part(index))
            .sum();
        to_step(bare, self.market.amount_step, Round::Nearest)
    }

    fn tell_bare(&mut self, index: usize) {
        if !std::mem::replace(&mut self.levels[index].told_bare, true) {
            let bare = self.unprotected();
            self.tell(format!(
                "{bare} of the grid’s position has no stop. It is too small for a stop of its own, and one for the whole position would also close what you added"
            ));
        }
    }

    fn stop_separately(&mut self, index: usize, bare: Option<f64>, view: &View<'_>) {
        if self.protection(index, State::Sending) || view.now < self.levels[index].protect_at {
            return;
        }
        if self.levels[index].stop_failed.is_some() {
            self.close_bare(index, view);
            return;
        }
        if self.stop_paced(index, view) {
            return;
        }
        let size = self.stop_size(index, bare);
        match protect_after_cancel(size, self.protection(index, State::Unknown)) {
            AfterCancel::Covered => {}
            AfterCancel::PlaceStop { .. } if self.cannot_stop(size) => self.tell_bare(index),
            // It would cover the whole position, which may hold more than the grid's part.
            // `check_position` settles that first.
            AfterCancel::PlaceStop { size } if self.too_small(size) && self.exceeded(view) => {}
            AfterCancel::PlaceStop { size } => {
                let key = self.send(Role::Stop(index), self.plan.stop_price, size, view);
                self.stop_sent(index, key, view.now);
            }
            // After a restore every stop is unknown until it is read, so look first.
            AfterCancel::PauseAndWarn if self.stops_first_until.is_some() => {}
            AfterCancel::PauseAndWarn => {
                if self.reason != Some(StopReason::StopUnconfirmed) {
                    self.halt(
                        StopReason::StopUnconfirmed,
                        "Your position may have no stop: an earlier stop or close has no answer yet"
                            .into(),
                    );
                }
            }
        }
    }

    /// A stop was refused, so this much of the fill is closed instead.
    fn close_bare(&mut self, index: usize, view: &View<'_>) {
        let level = &self.levels[index];
        let closes_rest = level
            .closes
            .iter()
            .any(|key| self.orders[key].state != State::Ended);
        if !level.close_due
            || self.protection(index, State::Unknown)
            || (level.cancel_closes && closes_rest)
        {
            return;
        }
        let size = self.closable(self.bare(index).unwrap_or(0.0), view.live);
        if size > 0.0 {
            let key = self.send(Role::Market(Some(index)), self.price(view), size, view);
            self.levels[index].markets.push(key);
        }
    }

    fn price(&self, view: &View<'_>) -> f64 {
        view.quote.map_or(self.plan.stop_price, |quote| quote.mark)
    }

    fn cancel_closes(&mut self, index: usize) {
        let level = &self.levels[index];
        if self.mode != Mode::Running || level.cancel_closes {
            for key in level.closes.clone() {
                self.cancel(key);
            }
        }
    }

    fn cancel_level(&mut self, index: usize, view: &View<'_>) {
        let running = self.mode == Mode::Running;
        let level = &self.levels[index];
        let Some(open) = level.open else {
            return;
        };
        let moving = running && self.moving.is_some();
        if !(level.condemned || !running || moving)
            || self.orders[&open].state == State::Ended
            || self.orders[&open].cancel != Cancel::No
        {
            return;
        }
        // The filled part gets its separate stop first. A loss close does not wait for it, nor
        // does a level whose own stop is gone, since filling on would only add to the risk.
        if !self.closing()
            && !self.attached_gone(index)
            && !self.full(index)
            && self.held(index) != Some(0.0)
        {
            let bare = self.bare(index);
            let given_up = self.stop_given_up(index);
            if self.cannot_stop(self.stop_size(index, bare)) {
                self.tell_bare(index);
            } else if bare != Some(0.0) && !given_up {
                self.stop_separately(index, bare, view);
                return;
            }
        }
        if moving && !self.levels[index].condemned {
            if view.now < self.paced_until {
                return;
            }
            self.paced_until = view.now + PACE_MS;
        }
        self.cancel(open);
    }

    fn cancel_open(&mut self, index: usize) {
        if let Some(open) = self.levels[index].open {
            self.cancel(open);
        }
    }

    fn cancel(&mut self, key: Key) {
        let order = self.order(key);
        if order.state != State::Live || order.cancel != Cancel::No {
            return;
        }
        let Some(id) = order.id.clone() else {
            return;
        };
        order.cancel = Cancel::Sent;
        let reduces = !matches!(order.role, Role::Open(_));
        self.effects.push(Effect::Cancel { key, id, reduces });
    }

    /// Removes the stops of a level that holds nothing, then frees it to open again.
    fn clear(&mut self, index: usize, live: f64) {
        if self.uncertain {
            return;
        }
        let level = &self.levels[index];
        if level.open.is_none() || self.level_state(index) != LevelState::Ended {
            return;
        }
        let stops: Vec<Key> = level.attached.iter().chain(&level.stops).copied().collect();
        if self.held(index) != Some(0.0) {
            // The level's own stop survived, so the separate one is one too many, unless
            // `fit_stops` has just chosen that one.
            let stays = |key: Key| self.orders[&key].cancel == Cancel::No;
            if self.attached_covers(index) && level.attached.is_some_and(stays) && !self.closing() {
                for key in self.levels[index].stops.clone() {
                    self.cancel(key);
                }
            }
            return;
        }
        if level
            .closes
            .iter()
            .chain(&level.markets)
            .any(|key| self.orders[key].state != State::Ended)
        {
            return;
        }
        if self.closing()
            && self.levels[index].filled > 0.0
            && (!self.proven_flat(live) || self.rests())
        {
            // A loss close removes stops only after a fresh flat read, and once no level is
            // left that could still fill.
            return;
        }
        for key in &stops {
            self.cancel(*key);
        }
        if stops
            .iter()
            .any(|key| self.orders[key].state != State::Ended)
        {
            return;
        }
        let level = &mut self.levels[index];
        let done = std::mem::replace(
            level,
            Level {
                refusals: level.refusals,
                retry_at: level.retry_at,
                ..Level::default()
            },
        );
        for key in done
            .open
            .into_iter()
            .chain(stops)
            .chain(done.closes)
            .chain(done.markets)
        {
            if let Some(order) = self.orders.remove(&key) {
                if self.ended.len() == KEPT_ENDED_ORDERS {
                    self.ended.pop_front();
                }
                self.ended.push_back(order);
            }
        }
    }

    /// Keeps one closing order per level, for everything the level holds. When the level has
    /// bought more, that order goes first, and the next is placed only once it is proven gone
    /// and its fills are booked, so the two never close more than was bought. It is not resized
    /// in place: on Hyperliquid that makes a new order under the same client ID, and a look-up
    /// from another server can find the old one (README, "Running").
    fn place_close(&mut self, index: usize, view: &View<'_>) {
        let level = &self.levels[index];
        if view.now < level.retry_at || level.cancel_closes {
            return;
        }
        let resting = |keys: &[Key]| -> f64 {
            keys.iter()
                .map(|key| &self.orders[key])
                .filter(|order| order.state != State::Ended)
                .map(|order| order.amount - order.filled)
                .sum()
        };
        let half = self.market.amount_step / 2.0;
        let rests = resting(&level.closes);
        let wanted = level.filled - level.closed - resting(&level.markets);
        if rests - wanted > half {
            // A fill was reported late, after this one was sized. It goes at once, as it could
            // close what other levels hold, and a smaller one follows.
            for key in level.closes.clone() {
                self.cancel(key);
            }
            return;
        }
        if wanted - rests < half {
            return;
        }
        let taken: f64 = self
            .levels
            .iter()
            .map(|level| resting(&level.closes) + resting(&level.markets))
            .sum();
        let price = self.plan.levels[index].close;
        let size = self.closable(wanted, view.live - (taken - rests));
        let least = self.least(price);
        // What is still to fill must not end up too small to close on its own.
        let rest = match self.level_state(index) {
            LevelState::Ended => 0.0,
            _ => self.plan.level_size - level.filled,
        };
        let strands = rest > half
            && steps(rest, self.market.amount_step, Round::Nearest)
                < steps(least, self.market.amount_step, Round::Nearest);
        if size < least || strands || size - rests < half {
            return;
        }
        // A copy from an older server can hold several. One without an answer may still rest.
        let open: Vec<Key> = level
            .closes
            .iter()
            .filter(|key| self.orders[key].state != State::Ended)
            .copied()
            .collect();
        if !open.is_empty() {
            let cancels = |key: &Key| {
                let order = &self.orders[key];
                order.state == State::Live && order.cancel == Cancel::No
            };
            let due = view.now >= level.close_rests_until.max(self.closes_paced_until);
            if due && open.iter().any(cancels) && self.may_tidy(view) {
                self.closes_paced_until = view.now + CLOSE_PACE_MS;
                for key in open {
                    self.cancel(key);
                }
            }
            return;
        }
        // The one that takes over from another does not wait again.
        if self.levels[index].closes.is_empty() && !self.may_tidy(view) {
            return;
        }
        let key = self.send(Role::Close(index), price, size, view);
        let level = &mut self.levels[index];
        level.closes.push(key);
        level.close_rests_until = view.now + CLOSE_RESTS_MS;
    }

    /// Opens one level at a time, nearest the market first: the next waits until this one's
    /// stop is confirmed.
    fn place_open(&mut self, view: &View<'_>) {
        let (Some(quote), None) = (view.quote, &self.moving) else {
            return;
        };
        if view.now < self.paced_until || self.unanswered() || self.mode != Mode::Running {
            return;
        }
        let bare = (0..self.levels.len())
            .any(|index| !self.attached_covers(index) && self.bare(index) != Some(0.0));
        if bare {
            return;
        }
        let resting: f64 = self
            .orders
            .values()
            .filter(|order| matches!(order.role, Role::Open(_)) && order.state != State::Ended)
            .map(|order| order.amount - order.filled)
            .sum();
        let size = self.plan.level_size;
        let ceiling = self.start.total_size() + self.market.amount_step / 2.0;
        if self.ledger.size + resting + size > ceiling {
            return;
        }
        let ready = |index: &usize| {
            let level = &self.levels[*index];
            level.open.is_none()
                && view.now >= level.retry_at
                && self.plan.may_rest(self.plan.levels[*index].open, quote)
        };
        let count = self.levels.len();
        let next = match self.params.side {
            GridSide::Long => (0..count).rev().find(ready),
            GridSide::Short => (0..count).find(ready),
        };
        if let Some(index) = next {
            self.paced_until = view.now + PACE_MS;
            let key = self.send(Role::Open(index), self.plan.levels[index].open, size, view);
            self.levels[index].open = Some(key);
        }
    }

    fn move_range(&mut self, view: &View<'_>) {
        if !self.settings.reanchor {
            self.moving = None;
            return;
        }
        if self.moving.is_some() {
            if self.orders.is_empty() {
                (self.plan, self.plan_terms) = self.moving.take().expect("just checked");
                self.moved_at = Some(view.now);
                self.revision += 1;
                for level in &mut self.levels {
                    *level = Level::default();
                }
            }
            return;
        }
        let Some(quote) = view.quote else {
            return;
        };
        let input = ReanchorInput {
            price: quote.mark,
            flat: self.flat() && self.levels.iter().all(|level| level.filled == 0.0),
            unanswered_command: self.unanswered(),
            since_last_ms: self.moved_at.map(|at| view.now - at),
        };
        // The account is read only when the price could move the range.
        let beyond = match self.params.side {
            GridSide::Long => quote.mark > self.plan.levels.last().map_or(f64::MAX, |l| l.open),
            GridSide::Short => quote.mark < self.plan.levels[0].open,
        };
        if !beyond || !input.flat || input.unanswered_command {
            return;
        }
        let Ok(context) = (view.context)() else {
            return;
        };
        match reanchor(&self.params, &context, &self.start, &self.plan, input) {
            Reanchor::Move(plan) => {
                self.move_refused = None;
                self.moving = Some((plan, context.terms()));
                // Nothing else may happen to a quiet grid, so the first cancel goes now.
                for index in 0..self.levels.len() {
                    self.cancel_level(index, view);
                }
            }
            Reanchor::PauseBelowMinimum => self.halt(
                StopReason::BelowMinimum,
                "At this price a level would be smaller than the exchange accepts".into(),
            ),
            Reanchor::Stay(crate::StayReason::Refused(refusal)) => {
                let refusal = refusal.to_string();
                if self.move_refused.as_ref() != Some(&refusal) {
                    self.tell(format!("The grid kept its range: {refusal}"));
                    self.move_refused = Some(refusal);
                }
            }
            Reanchor::Stay(_) => {}
        }
    }

    fn close_all(&mut self, view: &View<'_>) {
        let closes_rest =
            self.any(|order| matches!(order.role, Role::Close(_)) && order.state != State::Ended);
        // One close at a time, and none after one whose outcome is unknown.
        if self.any(|order| matches!(order.role, Role::Market(_)) && order.state != State::Ended)
            || self.close_given_up
            || view.now < self.close_retry_at
            || (self.close_after_closes && closes_rest)
        {
            return;
        }
        let size = self.closable(self.ledger.size, view.live);
        if size > 0.0 {
            self.close_after_closes = false;
            let key = self.send(Role::Market(None), self.price(view), size, view);
            // It goes out ahead of the cancels, which it does not wait for.
            let place = self.effects.pop().expect("just sent");
            self.effects.insert(0, place);
            debug_assert!(self.orders.contains_key(&key));
        }
    }

    fn finish(&mut self, view: &View<'_>) {
        let Mode::Stopping { close } = self.mode else {
            return;
        };
        self.give_up_closes(view);
        if self.rests() {
            return;
        }
        // A stop whose look-ups ran out cannot be settled, and must not keep the grid for ever.
        let lost = |order: &Order| order.state != State::Ended && order.is_lost();
        if !close {
            let settling = self.any(|order| {
                order.state != State::Ended
                    && !lost(order)
                    && (order.state != State::Live
                        || order.being_read()
                        || order.cancel == Cancel::Sent)
            });
            // A stop that is due to be sent again.
            let retrying = self.levels.iter().any(|level| level.protect_at > view.now);
            if !settling && !retrying {
                self.stopped(self.any(lost));
            }
            return;
        }
        if !self.flat() {
            if self.proven_flat(view.live) {
                self.tell("Your position closed outside the grid".into());
                self.ledger.size = 0.0;
                for level in &mut self.levels {
                    level.closed = level.filled;
                }
                self.finish_flat(view.live);
            }
            return;
        }
        if !self.positions_fresh {
            if !self.reading_positions && self.read_positions_at <= view.now {
                self.read_positions();
            }
            return;
        }
        if !self.proven_flat(view.live) {
            // The grid holds nothing, so all a stop for the whole position can do is close
            // the user's.
            let whole: Vec<Key> = self
                .orders
                .iter()
                .filter(|(_, order)| {
                    order.whole_position && order.state != State::Ended && !lost(order)
                })
                .map(|(key, _)| *key)
                .collect();
            if !whole.is_empty() {
                for key in whole {
                    self.cancel(key);
                }
                return;
            }
            self.tell(format!(
                "A position of {} is still open that the grid didn’t open. The grid’s other stops stay.",
                view.live
            ));
            self.stopped(self.any(lost));
            return;
        }
        if !self.any(|order| order.state != State::Ended && !lost(order)) {
            self.stopped(self.any(lost));
        }
    }

    /// A closing order that no look-up found would keep a grid that is ending for ever. The
    /// account's open orders do not hold it either, so it is not there. It can only reduce, and
    /// no other is sent for it.
    fn give_up_closes(&mut self, view: &View<'_>) {
        let missing: Vec<Key> = self
            .orders
            .iter()
            .filter(|(_, order)| matches!(order.role, Role::Close(_)))
            .filter(|(_, order)| order.state == State::Unknown && order.is_lost())
            .filter(|(_, order)| {
                let listed = |id: &String| (view.listed)(id);
                order.id.is_none() && order.client_id.as_ref().and_then(listed) == Some(false)
            })
            .map(|(key, _)| *key)
            .collect();
        for key in missing {
            self.ended(key, view.now);
            self.tell(
                "One closing order was never found, and it isn’t among your open orders. The grid is ending without it."
                    .into(),
            );
        }
    }

    fn stopped(&mut self, lost_stop: bool) {
        if lost_stop {
            self.tell(
                "We couldn’t confirm one of the grid’s stops. Check your open orders and position."
                    .into(),
            );
        }
        if self.any(|order| order.whole_position && order.state != State::Ended) {
            self.tell(
                "One of the grid’s stops covers your whole position, so it would also close anything you add."
                    .into(),
            );
        }
        self.mode = Mode::Stopped;
    }

    /// The stops go in the same step that proved the position gone.
    fn finish_flat(&mut self, live: f64) {
        for index in 0..self.levels.len() {
            self.clear(index, live);
        }
    }

    fn proven_flat(&self, live: f64) -> bool {
        self.positions_fresh && live.abs() < self.market.amount_step / 2.0
    }

    fn send(&mut self, role: Role, price: f64, amount: f64, view: &View<'_>) -> Key {
        let client_id = (view.mint)();
        let (opening, reducing) = self.sides();
        let open = matches!(role, Role::Open(_));
        let stop = matches!(role, Role::Stop(_));
        // A stop worth less than the minimum can be accepted and then refused when it fires,
        // so only one for the whole position is sure to work (contract, section 12).
        let whole = stop && self.too_small(amount);
        let kind = match role {
            Role::Open(_) | Role::Close(_) => OrderType::Limit,
            Role::Attached(_) | Role::Stop(_) | Role::Leftover => OrderType::StopLoss,
            Role::Market(_) => OrderType::Market,
        };
        let order = PlaceOrderOpts {
            symbol: self.symbol.clone(),
            kind,
            side: if open { opening } else { reducing },
            amount: if whole { 0.0 } else { amount },
            price: (kind != OrderType::Market).then_some(price),
            trigger_price: None,
            max_slippage_pct: None,
            stop_loss: open.then_some(self.plan.stop_price),
            take_profit: None,
            reduce_only: Some(!open),
            time_in_force: open.then_some(TimeInForce::PostOnly),
            trigger_type: None,
            tp_trigger_type: None,
            sl_trigger_type: None,
            client_order_id: Some(client_id.clone()),
            close: None,
            stp_mode: None,
            bybit_bbo: None,
            bybit_slippage_tolerance_ticks: None,
            implied_volatility: None,
            attached_stop_scope: (stop && !whole).then_some(AttachedStopScope::Order),
            replaces_order_id: None,
        };
        let key = self.add(Order {
            role,
            client_id: Some(client_id),
            id: None,
            price,
            amount,
            filled: 0.0,
            from_events: 0.0,
            state: State::Sending,
            cancel: Cancel::No,
            checks: 0,
            lost_cancels: 0,
            check_at: None,
            reading: false,
            read_again: false,
            rested: false,
            whole_position: whole,
            replaces: false,
        });
        self.effects.push(Effect::Place {
            order: Box::new(order),
        });
        key
    }

    /// When something is due with no event to bring it.
    pub(crate) fn wake_at(&self, now: f64) -> Option<f64> {
        if self.mode == Mode::Stopped {
            return None;
        }
        let checks = self
            .orders
            .values()
            .filter(|order| !order.reading)
            .filter_map(|order| order.check_at);
        let levels = self.levels.iter().flat_map(|level| {
            [
                level.retry_at,
                level.protect_at,
                level.close_rests_until,
                level.stop_rests_until,
            ]
        });
        let duration = self
            .settings
            .duration_ms
            .map(|duration| self.started_at + duration);
        let grace = self.mismatch_since.map(|since| since + POSITION_GRACE_MS);
        checks
            .chain(levels)
            .chain([
                self.paced_until,
                self.closes_paced_until,
                self.stops_paced_until,
                self.writes_at,
                self.close_retry_at,
                self.read_positions_at,
            ])
            .chain(duration)
            .chain(grace)
            .chain(self.stops_first_until)
            .filter(|at| *at > now)
            .min_by(f64::total_cmp)
    }

    pub(crate) fn state(&self, mark: Option<f64>) -> Value {
        let status = match self.mode {
            Mode::Running => "running",
            Mode::Paused => "paused",
            Mode::Stopping { .. } => "stopping",
            Mode::Stopped => "stopped",
        };
        let levels: Vec<Value> = self
            .plan
            .levels
            .iter()
            .enumerate()
            .map(|(index, prices)| {
                let level = &self.levels[index];
                let state = match self.level_state(index) {
                    LevelState::Unknown => "unknown",
                    LevelState::Resting => "resting",
                    LevelState::Ended if self.held(index) != Some(0.0) => "holding",
                    LevelState::Ended => "waiting",
                };
                let bare = !self.attached_covers(index) && self.bare(index) != Some(0.0);
                json!({
                    "open": prices.open,
                    "close": prices.close,
                    "state": state,
                    "filled": level.filled,
                    "closed": level.closed,
                    // What a separate stop covers is protected, whatever became of its own.
                    "unprotected": bare
                        || (level.condemned && !matches!(state, "waiting" | "holding")),
                })
            })
            .collect();
        let ids = |test: &dyn Fn(&Order) -> bool| -> Vec<&str> {
            self.orders
                .values()
                .filter(|order| order.state != State::Ended && test(order))
                .filter_map(|order| order.client_id.as_deref())
                .collect()
        };
        let stop_ids: Vec<&str> = self
            .orders
            .values()
            .filter(|order| order.role.is_stop() && order.state == State::Live)
            .filter_map(|order| order.id.as_deref())
            .collect();
        json!({
            "id": self.id,
            "symbol": self.symbol,
            "side": match self.params.side { GridSide::Long => "long", GridSide::Short => "short" },
            "status": status,
            "reason": self.reason.map(StopReason::as_str),
            "detail": self.detail,
            "lower": self.params.lower,
            "upper": self.params.upper,
            "spacing": match self.params.spacing { Spacing::Arithmetic => "arithmetic", Spacing::Geometric => "geometric" },
            "size": self.params.size,
            "levelSize": self.plan.level_size,
            "maxLoss": self.params.max_loss,
            "startedAt": self.started_at,
            "reanchor": self.settings.reanchor,
            "onDuration": match self.settings.on_duration { OnDuration::Keep => "keep", OnDuration::Close => "close" },
            "durationMs": self.settings.duration_ms,
            "shift": self.plan.shift,
            "levels": levels,
            "inventory": to_step(self.ledger.size, self.market.amount_step, Round::Nearest),
            "unprotectedSize": self.unprotected(),
            "averageEntry": (!self.flat()).then_some(self.ledger.average),
            "realizedPnl": self.ledger.realised - self.ledger.fees,
            "unrealizedPnl": mark.map(|mark| self.ledger.unrealised(mark)),
            "stopPrice": self.plan.stop_price,
            "stopOrderIds": stop_ids,
            "inFlight": ids(&|order| order.state == State::Sending),
            "unresolved": ids(&|order| order.state == State::Unknown),
        })
    }
}
