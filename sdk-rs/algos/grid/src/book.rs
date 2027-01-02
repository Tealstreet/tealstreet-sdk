//! One grid's state, and what it does next. Pure: events go in, [`Effect`]s come out, and
//! the factory runs them. Every rule about an answer comes from `outcome.rs`; this file
//! decides when to ask.
//!
//! [`GridBook::step`] derives each level's next write from what is known now, so a late
//! fill, a refused order and a resume all take the same path.

use std::collections::{BTreeMap, HashMap, VecDeque};

use safe_cex_engine::engine::Fill;
use safe_cex_engine::model::{
    AttachedStopScope, OrderSide, OrderType, PlaceOrderOpts, TimeInForce,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::answer::{AttachedRow, Content, Found, Looked, Placed, Status, StopLeg};
use crate::factory::ended::{EndedGrid, EndedStop, StopDone};
use crate::ledger::Ledger;
use crate::outcome::*;
use crate::plan::{
    Fees, GridParams, GridPlan, GridSide, MAX_GRID_LEVELS, MIN_GRID_LEVELS, Margin, MarketRules,
    PlanContext, Quote, Spacing, StartRefusal, Terms, plan,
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
/// Between two closing orders replaced anywhere in the grid. Each takes a cancel and a new order,
/// and Hyperliquid's writes leave 334 ms apart: any faster and they queue up, with every later
/// write behind them.
const CLOSE_PACE_MS: f64 = 700.0;
/// How long the shared stop stays before a larger one follows. The first one, a smaller one, and
/// one a cancel waits for never wait.
const STOP_RESTS_MS: f64 = 1_000.0;
/// Shared stops that ended are kept this long, in case a fill of one is reported late.
const KEPT_ENDED_STOPS: usize = 8;
/// How long the shared stop may go without an answer before it is looked up, and before another is
/// sent while the position is only the grid's (lead, 2026-12-30).
const STOP_ANSWER_MS: f64 = 3_000.0;
/// The most shared stops that have not ended, answered or not (lead, 2026-12-30). After that one
/// must end before another goes.
const OPEN_STOPS: usize = 3;
/// Cancelled levels looked up alone at once.
const LOOK_UPS: usize = 4;
/// How long the two shared reads may take, well inside the 8 seconds a server that stops has.
const SETTLE_MS: f64 = 2_000.0;
/// The exchange's clock and the server's may differ by this much.
const CLOCK_MARGIN_MS: f64 = 60_000.0;
/// How long a level that a list of fills says bought nothing is kept, in case that list was behind:
/// a fill that arrives in that time still gets its stop.
const LATE_FILL_MS: f64 = 3_000.0;
const UNCONFIRMED: &str = "we couldn’t confirm the ones the grid sent";
/// How long a fresh list of the open orders may take to say whether a stop is there. The grid then
/// pauses, and keeps asking.
const LIST_MS: f64 = 8_000.0;
/// Levels to cancel again wait this long for each other, so that they go in one command.
const CANCEL_AGAIN_MS: f64 = 250.0;
/// How often a level's cancel that never left is tried again before its outcome counts as unknown.
const UNSENT_CANCELS: u32 = 8;
/// How long a stop may stay unconfirmed before the trader is told (lead, 2026-12-31).
const STOP_NOTICE_MS: f64 = 5_000.0;
/// The stop that takes over is asked for again after this, `SHOW_READS` times. From then on only
/// every `LIST_MS`, as the account's grids share Hyperliquid's request limit.
const SHOW_MS: f64 = 2_000.0;
const SHOW_READS: usize = 4;
/// A missing stop that leaves no room for another is cancelled by its ID after this long. The next
/// one goes once that is answered (lead, 2026-12-31).
const MISSING_MS: f64 = 120_000.0;
/// How often the time in a saved copy goes up at most.
const SAVED_EVERY_MS: f64 = 600_000.0;
/// The exchange must refuse a shared stop that arrives this long after it was sent, or later.
const STOP_LIFE_MS: f64 = 10_000.0;
/// After this many in a row that came too late, the next goes without an expiry.
const EXPIRED_STOPS: u32 = 2;
/// How far past its expiry the exchange's own time must be before a stop nothing shows is dead.
const EXPIRY_MARGIN_MS: f64 = 5_000.0;
/// How long the exchange may take to show the stop sent for a missing one. Until it has, the grid
/// opens nothing; after this the trader is told (lead, 2026-12-31).
const SHOWN_MS: f64 = 5_000.0;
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
    /// The one stop the levels share.
    Stop,
    Close(usize),
    /// A market close: of the fills without a stop, or of everything.
    Market {
        all: bool,
    },
    /// A stop placed by a grid this one replaced, for a level it no longer has.
    Leftover,
}

impl Role {
    fn is_stop(self) -> bool {
        matches!(self, Self::Attached(_) | Self::Stop | Self::Leftover)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum State {
    Sending,
    /// May exist. Counted as live, never resent.
    Unknown,
    Live,
    /// A shared stop that neither a look-up nor a later list has, or that triggered without a word
    /// on its close. It protects nothing but may still be there, so it keeps its place until the
    /// exchange proves its end (lead, 2026-12-31).
    Missing,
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
    /// Cancels in a row that never left.
    #[serde(skip)]
    unsent_cancels: u32,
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
    /// The one stop above `OPEN_STOPS`: once the exchange has shown it, it takes over from the
    /// live ones.
    #[serde(default)]
    takes_over: bool,
    /// It stands in for one that went missing, which goes once the exchange has shown this one.
    #[serde(default)]
    stands_in: bool,
    /// A list of the open orders asked for after the exchange accepted it has it. The answer alone
    /// puts it into our own orders, and Hyperliquid's engine then answers a look-up from those, so
    /// neither shows it (lead, 2026-12-31).
    #[serde(skip)]
    shown: bool,
    /// When it was sent, or taken up from a saved copy.
    #[serde(skip)]
    asked_at: f64,
    /// When this copy of the grid sent it; unknown for one from a saved copy.
    #[serde(skip)]
    sent_at: Option<f64>,
    /// The two shared reads of [`Settle`] did not settle it.
    #[serde(skip)]
    alone: bool,
    /// When a list of fills, not a look-up, said what it filled.
    #[serde(skip)]
    settled_at: Option<f64>,
    /// Its look-ups found nothing. A list of the open orders asked for after this decides.
    #[serde(skip)]
    list_after: Option<f64>,
    /// When that list was last asked for, and how often. `checks` counts the look-ups.
    #[serde(skip)]
    listed_at: f64,
    #[serde(skip)]
    lists: usize,
    /// When a look-up last said that there is no such order. A failed one says nothing.
    #[serde(skip)]
    missed_at: Option<f64>,
    /// When the first of those look-ups was answered since one last found it.
    #[serde(skip)]
    first_missed_at: Option<f64>,
    /// The exchange's time after which it must refuse this stop. Gone once the stop was there: from
    /// then on it proves nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at: Option<f64>,
    /// When it was first known that the exchange is past that and the margin, on our clock. No look-up
    /// was on its way then, so what comes later was also asked for later.
    #[serde(skip)]
    expired_at: Option<f64>,
    /// When the next read goes that can prove it dead.
    #[serde(skip)]
    proof_at: Option<f64>,
    /// The exchange answered its placement, so it can't arrive any more. A connection that broke off
    /// says nothing about that (lead, 2026-12-31). Not known after a restart.
    #[serde(skip)]
    answered: bool,
    /// When a missing stop is cancelled by its ID, whatever else happens. Saved, so that a restart
    /// doesn't begin its two minutes again (lead, 2026-12-31).
    #[serde(default)]
    prove_at: Option<f64>,
    /// The one order with its client ID is not what the grid sent: the trader edited it, so it is
    /// theirs now, and is never cancelled (lead, 2026-12-31).
    #[serde(default)]
    theirs: bool,
    /// No such list came in time, and the user knows.
    #[serde(skip)]
    unproven: bool,
    #[serde(skip)]
    over: Over,
}

/// What is known about a missing stop since its grid ended.
#[derive(Clone, Debug, Default)]
struct Over {
    /// It may be all that protects a position, so it isn't cancelled.
    needed: bool,
    /// A look-up found it open.
    open: bool,
    /// The trader knows that it isn't confirmed.
    told: bool,
    /// The position and the stops there were when a list last missed it. Nothing is asked until
    /// they change.
    quiet: Option<Around>,
    /// Only a list asked for from then on says something about it.
    since: f64,
}

/// The position, and the other stops on its market.
type Around = (f64, Vec<OpenStop>);

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Level {
    open: Option<Key>,
    attached: Option<Key>,
    closes: Vec<Key>,
    filled: f64,
    closed: f64,
    refusals: u32,
    #[serde(skip)]
    retry_at: f64,
    /// Its opening order must go: the stop is refused, gone or unconfirmed.
    condemned: bool,
    stop_refused: bool,
    #[serde(skip)]
    close_rests_until: f64,
    /// The client ID its stop was sent with, in case no list ever shows it.
    stop_client_id: Option<String>,
    /// Its unconfirmed stop was read once more, after the user began to share the position.
    #[serde(skip)]
    looked_again: bool,
    /// The user knows that its own stop can also close part of what they added.
    told_too_large: bool,
}

/// What protects the fills whose level has no working stop of its own: one stop for all of them
/// (lead, 2026-12-30), or a market close if that is refused.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Guard {
    /// One, and for a moment also the one it replaces.
    stops: Vec<Key>,
    markets: Vec<Key>,
    stop_retries: u32,
    /// Refused in a row because they came after their expiry. At [`EXPIRED_STOPS`] at once if one
    /// could not even leave before it.
    #[serde(skip)]
    stops_expired: u32,
    /// A stop triggered, or ended without a word on how. Its close can be refused, so the position
    /// is read before another stop goes (lead, 2026-12-31).
    #[serde(skip)]
    triggered: bool,
    /// Refused in a row while another stop waited for its answer.
    #[serde(skip)]
    stops_dropped: u32,
    #[serde(skip)]
    protect_at: f64,
    /// The stop could not be placed, and why.
    stop_failed: Option<String>,
    close_due: bool,
    close_retries: u32,
    cancel_closes: bool,
    #[serde(skip)]
    rests_until: f64,
    /// The user knows that part of the position has no stop.
    told_bare: bool,
    /// No replacement for a stop that is too large could be placed.
    replace_failed: bool,
    /// The user knows that the stop can also close part of what they added.
    told_too_large: bool,
    /// The size whose stop the user knows is not confirmed yet.
    #[serde(skip)]
    told_waiting: Option<f64>,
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
    ReadOrders,
    /// Everything these orders filled since `from`, in one read.
    ReadFills {
        ids: Vec<String>,
        from: f64,
    },
    Tell {
        message: String,
    },
}

fn is_cancelled(order: &Order) -> bool {
    matches!(order.role, Role::Open(_)) && order.cancel != Cancel::No
}

/// Many cancelled levels settled by two reads instead of one for each (lead, 2026-12-31).
struct Settle {
    keys: Vec<Key>,
    asked: f64,
    /// The list of the open orders is there, and the fills are asked for.
    listed: bool,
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

/// What a grid opens with, and what it closes with.
fn sides(side: GridSide) -> (OrderSide, OrderSide) {
    match side {
        GridSide::Long => (OrderSide::Buy, OrderSide::Sell),
        GridSide::Short => (OrderSide::Sell, OrderSide::Buy),
    }
}

/// Whose an order with the client ID of one of the grid's stops is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Whose {
    Grids,
    Traders,
    Unclear,
}

/// When a missing stop taken up from a copy is cancelled: as was due, but never later than from new.
fn until_proven(due: Option<f64>, now: f64) -> f64 {
    due.unwrap_or(f64::MAX).min(now + MISSING_MS)
}

/// The ID of an open order, and what it is for.
pub(crate) type ListedOrder = (String, Content);

/// An open stop on the grid's market that only closes, whoever sent it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OpenStop {
    pub id: String,
    pub client_id: Option<String>,
    pub side: OrderSide,
    pub price: f64,
    /// What is left of it. Endless for the whole position.
    pub size: f64,
}

/// What the grid sees when it decides.
pub(crate) struct View<'a> {
    pub now: f64,
    pub quote: Option<Quote>,
    /// The account's position on the symbol, positive on the grid's side.
    pub live: f64,
    /// `live` is read, and no gap in the stream has made it old.
    pub live_known: bool,
    /// The stops that are open and can fire, without those a grid here is cancelling. `None` if the
    /// open orders aren't known.
    pub stops: &'a dyn Fn() -> Option<Vec<OpenStop>>,
    pub context: &'a dyn Fn() -> Result<PlanContext, String>,
    pub mint: &'a dyn Fn() -> String,
    /// The account's open orders with this client ID, if they are known: ID and content.
    pub listed: &'a dyn Fn(&str) -> Option<Vec<ListedOrder>>,
    /// When the last complete list of the account's open orders was asked for.
    pub orders_read_at: Option<f64>,
    pub writes: &'a Allowance,
    /// The exchange's time now, to choose an expiry from. `None` if it isn't known well enough, or if
    /// the account is out of requests: a write that arrives late costs five.
    pub exchange_now: Option<f64>,
    /// The latest time that the exchange itself gave, 0 before the first.
    pub exchange_said: f64,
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
    guard: Guard,
    orders: BTreeMap<Key, Order>,
    ended: VecDeque<Order>,
    strays: VecDeque<Fill>,
    next_key: Key,
    ledger: Ledger,
    mode: Mode,
    reason: Option<StopReason>,
    detail: String,
    started_at: f64,
    /// The latest time that a copy of it may carry.
    saved_at: std::cell::Cell<f64>,
    paced_until: f64,
    closes_paced_until: f64,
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
    /// The position may hold more than the grid does: it is larger, or was not read since a
    /// restart or a dropped stream. No new or larger stop may then count on it being only the
    /// grid's, and `shared` follows once that has lasted (lead, 2026-12-30).
    maybe_shared: bool,
    /// Since when a part has no stop and none may be sent.
    held_back_since: Option<f64>,
    /// The user knows about that part.
    told_held_back: bool,
    /// And how large it is.
    told_size: bool,
    /// Since when a stop is missing without the exchange showing the one in its place, and whether
    /// the user knows.
    unshown_since: Option<f64>,
    told_unshown: bool,
    /// Something filled while the position was being read, so that read proves nothing.
    read_outdated: bool,
    /// The server is stopping, so only the levels are cancelled.
    leaving: bool,
    /// Until then the levels to cancel again wait for each other.
    cancels_at: f64,
    settle: Option<Settle>,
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
    guard: Guard,
    orders: Vec<(Key, Order)>,
    /// Size, average, realised and fees.
    ledger: [f64; 4],
    running: bool,
    reason: Option<StopReason>,
    detail: String,
    started_at: f64,
    /// By the server's clock, never the device's. Goes up every ten minutes at most, so that a grid
    /// in which nothing happens isn't sent for it.
    #[serde(default)]
    pub(crate) saved_at: f64,
}

/// What the trader reads when a copy is refused, after the reason.
const REFUSED: &str = "so it can’t resume. Its stops stay and its open levels are cancelled. Stop it and start a new grid";

impl Saved {
    /// The stops that were missing when a stopped grid was saved.
    pub(crate) fn missing_stops(&self, symbol: &str) -> Vec<EndedStop> {
        let sound = |order: &&Order| {
            let ours = |id: &String| id.starts_with(safe_cex_engine::client_order_id::GRID_MARKER);
            order.is_over()
                && order.client_id.as_ref().is_some_and(ours)
                && order.price > 0.0
                && order.amount > 0.0
        };
        let side = sides(self.params.side).1;
        let orders = self.orders.iter().map(|(_, order)| order).filter(sound);
        orders
            .filter_map(|order| order.ended_stop(symbol, side))
            .collect()
    }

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
                    Role::Open(at) | Role::Attached(at) | Role::Close(at) => at,
                    Role::Stop | Role::Market { .. } | Role::Leftover => 0,
                };
                index < count && amounts(order) && named(order)
            })
            && self.guard.stops.iter().all(|key| is(key, Role::Stop))
            && self
                .guard
                .markets
                .iter()
                .all(|key| is(key, Role::Market { all: false }))
            && self.levels.iter().enumerate().all(|(at, level)| {
                level.filled >= 0.0
                    && level.closed >= 0.0
                    && level.open.iter().all(|key| is(key, Role::Open(at)))
                    && level.attached.iter().all(|key| is(key, Role::Attached(at)))
                    && level.closes.iter().all(|key| is(key, Role::Close(at)))
            })
    }
}

/// How long a refused stop waits before the next. Twice as long for a second one in a row that came
/// after its expiry, as each costs five requests of the account's limit. Any other never waits longer:
/// a part has no stop meanwhile, and that gains nothing (lead, 2026-12-31).
fn stop_retry_ms(placement: Placement, expired: u32) -> f64 {
    match placement {
        Placement::Expired => PROTECTION_RETRY_MS * f64::from(expired.max(1)),
        _ => PROTECTION_RETRY_MS,
    }
}

impl Order {
    /// A missing stop that the grid may still have to cancel once it has ended.
    fn is_over(&self) -> bool {
        self.role == Role::Stop && self.state == State::Missing && !self.theirs
    }

    fn ended_stop(&self, symbol: &str, side: OrderSide) -> Option<EndedStop> {
        Some(EndedStop::Open {
            client_id: self.client_id.clone()?,
            order_id: self.id.clone(),
            symbol: symbol.to_owned(),
            side,
            size: (!self.whole_position).then_some(self.amount),
            trigger: self.price,
            expires_at: self.expires_at.map(|at| at.ceil() as u64),
            answered: self.answered,
            told: self.over.told,
        })
    }

    fn being_read(&self) -> bool {
        self.reading || self.check_at.is_some() || (self.list_after.is_some() && !self.unproven)
    }

    fn unanswered(&self) -> bool {
        matches!(self.state, State::Sending | State::Unknown)
    }

    /// Another stop is to go for it, but nothing except its answer says it is there.
    fn not_shown(&self) -> bool {
        (self.takes_over || self.stands_in) && !self.shown && self.state == State::Live
    }

    /// It could be live, so no other may take its place. Also while its cancel has no answer.
    fn keeps_place(&self) -> bool {
        self.state != State::Ended
    }

    /// Its last cancel had no answer, and the next is not due yet.
    fn cancels_later(&self, now: f64) -> bool {
        self.lost_cancels > 0 && self.prove_at.is_some_and(|at| now < at)
    }

    /// The exchange never gave it an ID. Only its expiry or a cancel by its client ID can prove its
    /// end, and each only once it can't arrive any more.
    fn is_nameless(&self) -> bool {
        self.state == State::Missing && self.id.is_none()
    }

    /// Whether a missing stop without an ID can be cancelled by its client ID, and "it has ended"
    /// proves that. Before its expiry has passed, or before the exchange has answered its placement if
    /// it has none, it could still arrive after that answer. While an open order has the client ID it
    /// is not certain which one is meant: an edit by the trader makes a second one (lead, 2026-12-31).
    fn goes_by_client_id(&self, listed: Option<bool>) -> bool {
        let settled = match self.expires_at {
            Some(_) => self.expired_at.is_some(),
            None => self.answered,
        };
        self.is_nameless() && self.cancel == Cancel::No && listed == Some(false) && settled
    }

    /// That, and it isn't being cancelled: only a list says whether it is there.
    fn awaits_list(&self) -> bool {
        self.not_shown() && self.cancel == Cancel::No
    }

    fn next_list(&self) -> f64 {
        let often = self.awaits_list() && self.lists < SHOW_READS;
        self.listed_at + if often { SHOW_MS } else { LIST_MS }
    }

    /// Its look-ups ran out without an answer.
    fn is_lost(&self) -> bool {
        if self.state == State::Missing {
            return self.cancel != Cancel::Sent;
        }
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
            guard: Guard::default(),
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
            saved_at: std::cell::Cell::new(now),
            paced_until: 0.0,
            closes_paced_until: 0.0,
            writes_at: 0.0,
            uncertain: false,
            mismatch_since: None,
            shared: false,
            reading_positions: false,
            read_positions_at: 0.0,
            positions_fresh: false,
            maybe_shared: false,
            held_back_since: None,
            told_held_back: false,
            told_size: false,
            unshown_since: None,
            told_unshown: false,
            read_outdated: false,
            leaving: false,
            cancels_at: 0.0,
            settle: None,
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

    /// A copy saved elsewhere at `at` was seen. The grid's end is never recorded as earlier.
    pub(crate) fn note_copy(&self, at: f64) {
        self.saved_at.set(self.saved_at.get().max(at));
    }

    pub(crate) fn ended_at(&self, now: f64) -> u64 {
        self.saved_at.get().max(now).ceil() as u64
    }

    /// The stops that may still be there now that the grid has ended.
    pub(crate) fn missing_stops(&self) -> Vec<EndedStop> {
        let side = self.sides().1;
        let over = self.orders.values().filter(|order| order.is_over());
        over.filter_map(|order| order.ended_stop(&self.symbol, side))
            .collect()
    }

    /// What became of a stop that was missing when the grid ended.
    pub(crate) fn now(&self, stop: &EndedStop) -> EndedStop {
        let client_id = stop.client_id();
        let mut orders = self.orders.values().chain(&self.ended);
        let order = orders.find(|order| order.client_id.as_deref() == Some(client_id));
        let Some(order) = order else {
            return stop.clone();
        };
        let done = match order.state {
            State::Ended => StopDone::Gone,
            _ if order.theirs => StopDone::Left,
            _ => {
                let open = order.ended_stop(&self.symbol, self.sides().1);
                return open.unwrap_or_else(|| stop.clone());
            }
        };
        EndedStop::Settled {
            client_id: client_id.to_owned(),
            done,
        }
    }

    /// The open stops of a grid that ended on another server. It has no levels and no plan, and
    /// [`Self::settle_over`] is all it does.
    pub(crate) fn leftover(
        grid: &EndedGrid,
        symbol: &str,
        price_tick: f64,
        amount_step: f64,
        now: f64,
    ) -> Option<Self> {
        let open = |stop: &EndedStop| match stop {
            EndedStop::Open { side, .. } => Some(*side),
            EndedStop::Settled { .. } => None,
        };
        let side = match grid.stops.iter().find_map(open)? {
            OrderSide::Sell => GridSide::Long,
            OrderSide::Buy => GridSide::Short,
        };
        let params = GridParams {
            side,
            lower: 0.0,
            upper: 0.0,
            levels: 0,
            spacing: Spacing::Arithmetic,
            size: 0.0,
            max_loss: 0.0,
        };
        let plan = GridPlan {
            side,
            levels: Vec::new(),
            level_size: 0.0,
            notional: 0.0,
            stop_price: 0.0,
            liquidation_price: None,
            shift: 0,
        };
        let settings = Settings {
            reanchor: false,
            on_duration: OnDuration::Keep,
            duration_ms: None,
        };
        let market = MarketRules {
            price_tick,
            price_digits: None,
            amount_step,
            min_amount: 0.0,
            min_notional: 0.0,
            contract_size: 1.0,
        };
        let fees = Fees {
            maker: 0.0,
            taker: 0.0,
        };
        let terms = Terms { market, fees };
        let mut book = Self::new(
            grid.id.clone(),
            symbol.to_owned(),
            params,
            settings,
            terms,
            plan,
            now,
        );
        book.mode = Mode::Stopped;
        for stop in &grid.stops {
            let EndedStop::Open {
                client_id,
                order_id,
                size,
                trigger,
                expires_at,
                answered,
                told,
                ..
            } = stop
            else {
                continue;
            };
            let expires_at = expires_at.map(|at| at as f64);
            let key = book.add(Order {
                role: Role::Stop,
                client_id: Some(client_id.clone()),
                id: order_id.clone(),
                price: *trigger,
                amount: size.unwrap_or(0.0),
                filled: 0.0,
                from_events: 0.0,
                state: State::Missing,
                cancel: Cancel::No,
                checks: 0,
                lost_cancels: 0,
                unsent_cancels: 0,
                check_at: None,
                reading: false,
                read_again: false,
                rested: false,
                whole_position: size.is_none(),
                replaces: false,
                takes_over: false,
                stands_in: false,
                shown: false,
                asked_at: now,
                sent_at: None,
                alone: false,
                settled_at: None,
                list_after: None,
                listed_at: 0.0,
                lists: 0,
                missed_at: None,
                first_missed_at: None,
                prove_at: None,
                expires_at,
                expired_at: None,
                proof_at: expires_at.map(|_| now),
                answered: *answered,
                theirs: false,
                unproven: false,
                over: Over {
                    told: *told,
                    ..Over::default()
                },
            });
            book.guard.stops.push(key);
        }
        Some(book)
    }

    pub(crate) fn saved(&self, now: f64) -> Value {
        self.note_copy((now / SAVED_EVERY_MS).floor() * SAVED_EVERY_MS);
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
            guard: self.guard.clone(),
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
            saved_at: self.saved_at.get(),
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
        grid.saved_at.set(saved.saved_at);
        grid.from_copy = true;
        grid.adds_up = adds_up;
        let [size, average, realised, fees] = saved.ledger;
        grid.ledger = grid.ledger.restored(size, average, realised, fees);
        grid.plan = saved.plan;
        grid.moved_at = saved.moved_at;
        grid.levels = saved.levels;
        grid.guard = saved.guard;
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
            order.asked_at = now;
            order.proof_at = order.expires_at.map(|_| now);
            // A missing stop stays one, with its place in the count.
            match order.state {
                State::Ended => {}
                State::Missing => order.prove_at = Some(until_proven(order.prove_at, now)),
                _ => order.state = State::Unknown,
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
        // What a shared stop closed can be booked only while both hold some of the same levels.
        let same_level = |index: usize| {
            let open = self.levels.get(index).and_then(|level| level.open);
            open.and_then(|key| self.orders[&key].client_id.as_deref())
                .is_some_and(|id| old.knows(id))
        };
        let same =
            self.plan.stop_price == old.plan.stop_price && (0..self.levels.len()).any(same_level);
        let taken: Vec<Order> = sent()
            .filter(|order| order.client_id.is_some() && !known(order))
            .filter_map(|order| {
                let role = match order.role {
                    // It ended and closed nothing, so there is nothing to book.
                    _ if order.state == State::Ended && order.filled == 0.0 => return None,
                    // It keeps its place in the count here too.
                    Role::Stop if order.state == State::Missing => order.role,
                    // Beside a stop of its own, one that is still open would be one too many.
                    Role::Stop
                        if same && (order.state == State::Ended || self.guard.stops.is_empty()) =>
                    {
                        order.role
                    }
                    Role::Stop | Role::Leftover if order.state != State::Ended => Role::Leftover,
                    Role::Market { all: false } if same => order.role,
                    _ => return None,
                };
                Some(Order {
                    role,
                    // Read again, so this grid books the fill itself.
                    filled: 0.0,
                    from_events: 0.0,
                    // Only an answer proves that a stop has left, and only then can it be absent.
                    state: match (order.role, order.state) {
                        (Role::Stop, State::Sending | State::Missing) => order.state,
                        _ => State::Unknown,
                    },
                    cancel: Cancel::No,
                    reading: false,
                    read_again: false,
                    asked_at: now,
                    list_after: None,
                    missed_at: None,
                    first_missed_at: None,
                    prove_at: (order.state == State::Missing)
                        .then(|| until_proven(order.prove_at, now)),
                    expired_at: None,
                    proof_at: order.expires_at.map(|_| now),
                    unproven: false,
                    ..order.clone()
                })
            })
            .collect();
        for order in taken {
            let role = order.role;
            let key = self.add(order);
            self.check(key, now, true);
            match role {
                Role::Stop => self.guard.stops.push(key),
                Role::Market { all: false } => self.guard.markets.push(key),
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
        let closing = self
            .any(|order| matches!(order.role, Role::Market { .. }) && order.state != State::Ended);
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

    /// [`Self::suspend`] for a server that is stopping. Closing orders stay too: they can only
    /// reduce the position, and their cancels would take the time the levels need.
    pub(crate) fn leave(&mut self, reason: StopReason, view: &View<'_>) -> Vec<Effect> {
        self.leaving = true;
        self.suspend(reason, view)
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
                && !self.stays(order)
                && !order.is_lost()
                && (!order.role.is_stop() || order.state != State::Live)
        })
    }

    /// A closing order, once the server is stopping.
    fn stays(&self, order: &Order) -> bool {
        self.leaving && matches!(order.role, Role::Close(_))
    }

    /// The orders that can still trade and should not: `None` for one the exchange never named.
    pub(crate) fn resting_ids(&self) -> Vec<Option<String>> {
        self.orders
            .values()
            .filter(|order| !order.role.is_stop() && order.state != State::Ended)
            .filter(|order| !self.stays(order))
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
        if self.any(Order::is_nameless) {
            return Err(
                "One of the grid’s stops isn’t confirmed yet, and the exchange hasn’t named it. The grid keeps looking for it. Try again later, or stop the grid."
                    .into(),
            );
        }
        if self.replacement_unshown() {
            return Err(
                "The exchange hasn’t shown the stop that replaces a missing one yet. Try again in a moment, or stop the grid."
                    .into(),
            );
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
            level.looked_again = false;
        }
        self.guard.stop_retries = 0;
        self.guard.stops_expired = 0;
        self.guard.stop_failed = None;
        self.guard.replace_failed = false;
        self.guard.close_due = false;
        self.guard.close_retries = 0;
        self.guard.cancel_closes = false;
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
            let price = (fill.price > 0.0).then_some(fill.price);
            self.filled(key, total, price, now);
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
    /// only asks for a read. One whose cancel is not answered yet is read a second later: many
    /// orders share that answer, and if it is lost, it must not leave them all in doubt.
    pub(crate) fn unlisted(&mut self, ids: &[String], now: f64) {
        let keys: Vec<Key> = self
            .orders
            .iter()
            .filter(|(_, order)| {
                order.state == State::Live
                    && order.check_at.is_none()
                    && !order.reading
                    && matches!(order.cancel, Cancel::No | Cancel::Sent)
                    && order.id.as_ref().is_some_and(|id| ids.contains(id))
            })
            .map(|(key, _)| *key)
            .collect();
        for key in keys {
            let at_once = self.order(key).cancel == Cancel::No;
            self.check(key, now, at_once);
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

    /// `late` is an answer after the grid gave up waiting, which only settles a shared stop.
    pub(crate) fn placed(&mut self, key: Key, answer: Placed, late: bool, now: f64) {
        let Some(order) = self.orders.get_mut(&key) else {
            return;
        };
        let unknown =
            matches!(answer, Placed::Failed { placement, .. } if placement == Placement::Unknown);
        order.answered |= !unknown;
        if late && (order.role != Role::Stop || unknown) {
            return;
        }
        let (role, replaces, amount) = (order.role, order.replaces, order.amount);
        let expires = order.expires_at.is_some();
        let missing = order.state == State::Missing;
        // Nor does an answer that comes after a stop went missing bring it back: only a list or a
        // look-up does. But it names it, or refuses it, which ends it.
        let refused = |placed: &Placed| matches!(placed, Placed::Failed { placement, .. } if *placement != Placement::Unknown);
        let settled = matches!(order.state, State::Live | State::Ended)
            || (missing && (order.id.is_some() || !refused(&answer)));
        if role == Role::Stop && settled {
            // Otherwise a look-up was faster, and what it found is newer than this.
            if let Placed::Accepted { id: Some(id), .. } = answer
                && Some(&id) != order.client_id.as_ref()
            {
                self.named(key, id, now);
            }
            return;
        }
        match answer {
            Placed::Accepted { id, stop, reason } => {
                let order = self.order(key);
                order.state = State::Live;
                order.expires_at = None;
                order.check_at = None;
                // A stop for the whole position is answered with its client ID, which no
                // fill or row carries. A read gives the real one.
                match id.filter(|id| Some(id) != order.client_id.as_ref()) {
                    Some(id) => self.named(key, id, now),
                    None => self.check(key, now, true),
                }
                match role {
                    Role::Open(index) => self.level_accepted(index, stop, &reason, now),
                    Role::Market { .. } => {
                        // It fills at once or not at all, so an answer without a fill is read.
                        if self.order(key).state == State::Live {
                            self.check(key, now, false);
                        }
                        self.outdate_positions();
                    }
                    Role::Stop => {
                        self.guard.stop_retries = 0;
                        self.guard.stops_expired = 0;
                        self.guard.stops_dropped = 0;
                        self.told_held_back = false;
                    }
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
                // Long after the grid gave up waiting, all that is new is the room it leaves.
                if late {
                    return;
                }
                // Its own expiry cut its wait short. Without one it would have left later.
                let cut_short = expires && placement == Placement::NeverLeft;
                if role == Role::Stop {
                    let expired = &mut self.guard.stops_expired;
                    match placement {
                        Placement::Expired => *expired += 1,
                        // The next one has none, so it waits as long as any other order.
                        _ if cut_short => *expired = EXPIRED_STOPS,
                        // From two on no stop has an expiry, until the exchange accepts one.
                        _ if *expired < EXPIRED_STOPS => *expired = 0,
                        _ => {}
                    }
                }
                match role {
                    // It may rest or have filled. It is looked up first, and only if that finds
                    // nothing does the grid pause and say so. No other goes out meanwhile.
                    Role::Close(_)
                        if placement == Placement::Unknown && self.mode == Mode::Running => {}
                    Role::Open(index) | Role::Close(index) => {
                        self.level_failed(index, role, placement, &reason, now)
                    }
                    // Its look-ups, and then a list of the open orders, say whether it is there.
                    Role::Stop if placement == Placement::Unknown => {}
                    // The exchange never refused it, so it doesn't count towards a close at market.
                    Role::Stop if cut_short && (replaces || !self.other_stop_stands()) => {
                        self.guard.protect_at = now + PROTECTION_RETRY_MS;
                    }
                    Role::Stop if replaces => {
                        self.replacement_failed(placement, amount, &reason, now)
                    }
                    // Another one covers, or may. Once that is known, `protect` decides again
                    // (lead, 2026-12-30).
                    Role::Stop if self.other_stop_stands() => {
                        // With all of them answered, the next part fill waits for nothing.
                        if self.stop_waits_for_answer() {
                            self.guard.protect_at = now + STOP_ANSWER_MS;
                        }
                        self.guard.stops_dropped += 1;
                        // Once may be chance. After that the part has been without for too long.
                        if self.guard.stops_dropped > 1 {
                            self.held_back(0.0, UNCONFIRMED, now);
                        }
                    }
                    Role::Stop => self.stop_failed(placement, reason, now),
                    Role::Market { all } => self.market_failed(all, placement, &reason, now),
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
            unsent_cancels: 0,
            check_at: None,
            reading: false,
            read_again: false,
            rested: false,
            whole_position: false,
            replaces: false,
            takes_over: false,
            stands_in: false,
            shown: false,
            asked_at: now,
            sent_at: None,
            alone: false,
            settled_at: None,
            list_after: None,
            listed_at: 0.0,
            lists: 0,
            missed_at: None,
            first_missed_at: None,
            prove_at: None,
            expires_at: None,
            expired_at: None,
            proof_at: None,
            answered: false,
            theirs: false,
            unproven: false,
            over: Over::default(),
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

    fn stop_failed(&mut self, placement: Placement, reason: String, now: f64) {
        let bare = self.bare_of(false);
        let guard = &mut self.guard;
        match separate_stop(placement, guard.stop_retries, bare) {
            StopAction::Retry => {
                guard.protect_at = now + stop_retry_ms(placement, guard.stops_expired);
                guard.stop_retries += 1;
            }
            StopAction::LookUp => {}
            StopAction::PauseUnconfirmed { warn } => {
                guard.stop_failed = Some(reason.clone());
                let message = if warn {
                    format!("Your position may have no stop. We couldn’t confirm it: {reason}")
                } else {
                    format!("A separate stop wasn’t placed: {reason}")
                };
                self.halt(StopReason::StopUnconfirmed, message);
            }
            StopAction::CloseThenPause { size } => {
                guard.stop_failed = Some(reason.clone());
                guard.close_due = true;
                guard.close_retries = 0;
                guard.protect_at = 0.0;
                let message = format!(
                    "The exchange refused a stop, so {size} is being closed at market: {reason}"
                );
                self.halt(StopReason::StopUnconfirmed, message);
            }
        }
    }

    fn market_failed(&mut self, all: bool, placement: Placement, reason: &str, now: f64) {
        let closes_rest = self.closes_rest();
        let retries = if all {
            self.close_retries
        } else {
            self.guard.close_retries
        };
        let action = market_close(placement, retries, closes_rest);
        let retry_at = now + PROTECTION_RETRY_MS;
        match (action, all) {
            (CloseAction::KeepStopsAndTellUser, false) => {
                self.guard.close_due = false;
                let message = if placement == Placement::Unknown {
                    format!("We couldn’t confirm the close. Check your position: {reason}")
                } else {
                    let size = self.unprotected();
                    let stop = self.guard.stop_failed.clone().unwrap_or_default();
                    format!("{size} has no stop. Stop: {stop}. Close: {reason}")
                };
                self.halt(StopReason::StopUnconfirmed, message);
            }
            (CloseAction::KeepStopsAndTellUser, true) => {
                self.close_given_up = placement != Placement::Unknown;
                self.tell(format!(
                    "The grid couldn’t close your position. Its stops stay. Check your position: {reason}"
                ));
            }
            (action, false) => {
                self.guard.close_retries += 1;
                self.guard.protect_at = retry_at;
                self.guard.cancel_closes |= action == CloseAction::CancelClosingLevelsThenRetry;
            }
            (action, true) => {
                self.close_retries += 1;
                self.close_retry_at = retry_at;
                self.close_after_closes = action == CloseAction::CancelClosingLevelsThenRetry;
            }
        }
    }

    /// The answer to one cancel of many orders. If it is lost, the trader gets one message, not one
    /// for every level.
    pub(crate) fn cancels_answered(
        &mut self,
        answers: impl Iterator<Item = (Key, CancelOutcome)>,
        now: f64,
    ) {
        let before = self.effects.len();
        for (key, outcome) in answers {
            self.cancelled(key, outcome, now);
        }
        let (told, other): (Vec<_>, Vec<_>) = self
            .effects
            .drain(before..)
            .partition(|effect| matches!(effect, Effect::Tell { .. }));
        self.effects.extend(other);
        if told.len() < 2 {
            self.effects.extend(told);
            return;
        }
        let message = format!(
            "We couldn’t confirm that {} levels were cancelled",
            told.len()
        );
        let said =
            |effect: &Effect| matches!(effect, Effect::Tell { message } if *message == self.detail);
        if told.iter().any(said) {
            self.detail = message.clone();
        }
        self.tell(message);
    }

    pub(crate) fn cancelled(&mut self, key: Key, outcome: CancelOutcome, now: f64) {
        let Some(order) = self.orders.get_mut(&key) else {
            return;
        };
        if order.state == State::Ended {
            return;
        }
        let role = order.role;
        if role == Role::Stop {
            self.stop_cancelled(key, outcome, now);
            return;
        }
        // One order that something else is cancelling holds back the whole command.
        if outcome == CancelOutcome::NotSent
            && matches!(role, Role::Open(_))
            && order.unsent_cancels < UNSENT_CANCELS
        {
            order.unsent_cancels += 1;
            order.cancel = Cancel::No;
            self.cancels_at = now + CANCEL_AGAIN_MS;
            return;
        }
        if !matches!(
            outcome,
            CancelOutcome::Unconfirmed | CancelOutcome::EndedUnread | CancelOutcome::NotSent
        ) {
            order.cancel = Cancel::Answered;
            self.check(key, now, true);
            return;
        }
        order.cancel = Cancel::Lost;
        self.check(key, now, false);
        self.cancel_lost(key, role);
    }

    /// The answer to a cancel by ID proves a shared stop's end: the exchange cancelled it, or says
    /// that it is no longer open. No look-up has to agree, as those can lag (lead, 2026-12-31).
    fn stop_cancelled(&mut self, key: Key, outcome: CancelOutcome, now: f64) {
        let order = self.order(key);
        // One that never left says nothing about the stop either.
        if matches!(outcome, CancelOutcome::Unconfirmed | CancelOutcome::NotSent) {
            if order.state != State::Missing {
                order.cancel = Cancel::Lost;
                self.check(key, now, false);
                self.cancel_lost(key, Role::Stop);
                return;
            }
            // It keeps its place, and is cancelled again with a later list.
            order.cancel = Cancel::No;
            order.prove_at = Some(now + LIST_MS);
            order.lost_cancels += 1;
            let lost = order.lost_cancels;
            if matches!(self.mode, Mode::Running | Mode::Paused) {
                self.pause_for_nameless(key);
            }
            if lost == LOST_CANCELS {
                self.cancel_unconfirmed(Role::Stop);
            }
            return;
        }
        order.cancel = Cancel::Answered;
        let nameless = order.is_nameless();
        self.ended(key, now);
        if nameless {
            self.nameless_settled();
        }
        // What it filled first is still to be booked.
        self.check(key, now, true);
        if outcome != CancelOutcome::Confirmed {
            self.stop_triggered();
        }
    }

    fn stop_triggered(&mut self) {
        self.guard.triggered = true;
        self.outdate_positions();
    }

    /// One that makes room for another closing order or stop is looked up and cancelled again
    /// first. The grid pauses and says so after a few in a row, or if the look-ups find nothing.
    fn cancel_lost(&mut self, key: Key, role: Role) {
        let makes_room = self.mode == Mode::Running
            && match role {
                Role::Close(_) => !self.guard.cancel_closes,
                Role::Stop => self.bare_of(true) == Some(0.0),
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

    /// Said with a closing order that could not be settled.
    fn stop_stays(&self, index: usize) -> &'static str {
        if self.held(index) != Some(0.0) && self.bare(index) == Some(0.0) {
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
                    self.attached_live(index) && (self.full(index) || !self.stop_given_up());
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
            Role::Attached(_) | Role::Stop | Role::Leftover => {
                let message = "We couldn’t confirm that an old stop was cancelled".into();
                // The pause goes on naming the size without a stop (lead, 2026-12-31).
                let sized = self.told_size || self.told_held_back;
                if self.mode == Mode::Paused && sized && self.unprotected() > 0.0 {
                    self.tell(message);
                } else {
                    self.halt(StopReason::StopUnconfirmed, message);
                }
            }
            Role::Close(index) => self.halt(
                StopReason::UnknownOutcome,
                format!(
                    "We couldn’t confirm that a closing order was cancelled{}",
                    self.stop_stays(index)
                ),
            ),
            Role::Market { .. } => self.halt(
                StopReason::UnknownOutcome,
                "We couldn’t confirm that a closing order was cancelled".into(),
            ),
        }
    }

    /// `same` is how many of the account's open orders have the client ID that was looked up.
    pub(crate) fn looked_up(&mut self, key: Key, found: Looked, same: usize, now: f64) {
        let Some(order) = self.orders.get_mut(&key) else {
            return;
        };
        order.reading = false;
        let found = match found {
            Looked::Found(found)
                if order.role == Role::Stop
                    && order.id.is_none()
                    && same <= 1
                    && order.state != State::Ended =>
            {
                match self.whose(key, found.content, found.triggered) {
                    Whose::Grids => Looked::Found(found),
                    Whose::Unclear => Looked::Unclear,
                    Whose::Traders => return self.traders(key, now),
                }
            }
            Looked::Found(found) if order.role == Role::Stop => {
                match order.id.as_ref().is_none_or(|id| *id == found.id) {
                    // Which of the two it means is not known.
                    _ if same > 1 => Looked::Unclear,
                    true => Looked::Found(found),
                    // The trader edited it, which made another order with the same client ID.
                    false => Looked::Missing,
                }
            }
            found => found,
        };
        let order = self.order(key);
        if order.state == State::Ended {
            match found {
                _ if order.role != Role::Stop => {}
                Looked::Found(found) if found.status == Status::Ended => {
                    self.filled(key, found.filled, None, now);
                }
                // The cancel was answered, but this read is older than that.
                _ => {
                    order.checks += 1;
                    order.check_at = next_settle_check(order.checks - 1).map(|ms| now + ms as f64);
                }
            }
            return;
        }
        let found = match found {
            Looked::Found(found) => found,
            nothing => {
                if nothing == Looked::Missing {
                    order.missed_at = Some(now);
                    order.first_missed_at.get_or_insert(now);
                }
                // While a list decides, a look-up goes with each of them.
                let listing = order.list_after.is_some() && order.cancel == Cancel::No;
                if order.role != Role::Stop || !listing {
                    self.still_unsettled(key, now);
                }
                return;
            }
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
        let named = self.order(key).id.is_some();
        self.named(key, found.id, now);
        self.filled(key, found.filled, None, now);
        let Some(order) = self.orders.get_mut(&key) else {
            return;
        };
        if order.state == State::Ended {
            return;
        }
        if order.role == Role::Stop && found.triggered {
            let first = order.state != State::Missing;
            self.missing(key, SHOW_MS, now);
            if first {
                self.order(key).check_at = Some(now + SETTLE_CHECKS_MS[0] as f64);
                self.stop_triggered();
            }
            return;
        }
        match (found.status, order.cancel) {
            // By client ID that proves only what became of the last order that had it. The ID it
            // gave does the rest: the answer to a cancel by that is proof (lead, 2026-12-31).
            (Status::Ended, _) if order.role == Role::Stop && !named => {
                self.missing(key, 0.0, now);
            }
            (Status::Ended, _) => self.ended(key, now),
            // The read is older than the cancel it should show.
            (Status::Open, Cancel::Answered) => self.still_unsettled(key, now),
            // The grid has ended: [`Self::settle_over`] decides what becomes of it.
            (Status::Open, _) if self.mode == Mode::Stopped => order.over.open = true,
            (Status::Open, cancel) => {
                if order.role == Role::Stop && order.unanswered() {
                    // It stands after all, so the refusals before it were not in a row.
                    self.guard.stops_dropped = 0;
                }
                order.rested = true;
                order.state = State::Live;
                order.check_at = None;
                order.checks = 0;
                order.missed_at = None;
                order.first_missed_at = None;
                order.prove_at = None;
                if !order.not_shown() {
                    order.list_after = None;
                    order.unproven = false;
                }
                if cancel == Cancel::Lost {
                    // Proven still open, so cancelling again is not a blind resend.
                    order.cancel = Cancel::No;
                    if matches!(order.role, Role::Open(_)) && self.cancels_at <= now {
                        self.cancels_at = now + CANCEL_AGAIN_MS;
                    }
                }
            }
        }
    }

    fn still_unsettled(&mut self, key: Key, now: f64) {
        let order = self.order(key);
        // It is looked up with each list, and has no round of its own.
        if order.state == State::Missing {
            order.check_at = None;
            return;
        }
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
            // It may not even have left yet.
            Role::Stop if state == State::Sending => {
                self.order(key).check_at = Some(now + LIST_MS);
            }
            // Its cancel had no answer either, and no look-up has it.
            Role::Stop if state != State::Live || cancel == Cancel::Lost => {
                let order = self.order(key);
                order.state = State::Unknown;
                order.cancel = Cancel::No;
                self.ask_lists(key, now);
            }
            Role::Attached(index) => {
                let bare = self.bare(index);
                if let AttachedStop::CancelLevelAndPause { warn } =
                    attached_stop_unconfirmed(checks, bare)
                {
                    self.order(key).state = State::Unknown;
                    self.levels[index].condemned = true;
                    if self.levels[index].looked_again {
                        // The user knows from the first time.
                        return;
                    }
                    let open = self.plan.levels[index].open;
                    let filled = bare.unwrap_or(self.levels[index].filled);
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

    /// From here on a list of the open orders decides whether it is there.
    fn ask_lists(&mut self, key: Key, now: f64) {
        let order = self.order(key);
        order.list_after = Some(now);
        order.lists = 0;
        self.read_orders(key, now);
    }

    fn read_orders(&mut self, key: Key, now: f64) {
        let order = self.order(key);
        order.listed_at = now;
        order.lists += 1;
        if !self
            .effects
            .iter()
            .any(|one| matches!(one, Effect::ReadOrders))
        {
            self.effects.push(Effect::ReadOrders);
        }
    }

    /// Settles the shared stops that have no answer. One is looked up after a while. If that finds
    /// nothing, a fresh list of the open orders decides, but only once its command has ended:
    /// before that it may still leave (lead, 2026-12-30).
    fn settle_stops(&mut self, view: &View<'_>) {
        for key in self.guard.stops.clone() {
            if self.mode == Mode::Stopped {
                self.settle_over(key, view);
                continue;
            }
            let order = &self.orders[&key];
            if order.state == State::Sending
                && order.checks == 0
                && !order.being_read()
                && view.now >= order.asked_at + STOP_ANSWER_MS
            {
                self.check(key, view.now, true);
                continue;
            }
            if order.state == State::Ended {
                continue;
            }
            // Nothing shows it, and it can't arrive any more. Both reads can lag behind one that was
            // accepted in time, so only the answer to its cancel proves its end (lead, 2026-12-31).
            // Without room for another there is nothing to wait for.
            if self.is_expired(key, view) && self.orders[&key].lost_cancels == 0 {
                let wait = if self.stops_full() { 0.0 } else { MISSING_MS };
                self.mark_missing(key, wait, view.now);
            }
            let order = &self.orders[&key];
            let listed = self.listed(key, view);
            // The exchange accepted it, but its look-ups found nothing. What the open orders hold
            // still covers. Without that a fresh list decides.
            if order.state == State::Live
                && order.cancel == Cancel::No
                && !order.being_read()
                && !order.not_shown()
                && next_settle_check(order.checks).is_none()
                && listed == Some(false)
            {
                self.order(key).state = State::Unknown;
                self.ask_lists(key, view.now);
                continue;
            }
            // One without an answer counts too once its look-ups have found nothing.
            let doubtful = order.state == State::Missing
                || (order.state == State::Unknown && order.list_after.is_some());
            if order.goes_by_client_id(listed)
                && self.needs_no_stop()
                && !order.cancels_later(view.now)
            {
                self.cancel_by_client_id(key);
                continue;
            }
            if doubtful && order.cancel == Cancel::No && order.id.is_some() && listed != Some(true)
            {
                if self.needs_no_stop() && !order.cancels_later(view.now) {
                    self.cancel(key);
                    continue;
                }
                // `prove_missing` cancels it, once this step has sent another one for it.
                if order.state == State::Unknown && self.unwanted(view) {
                    self.missing(key, 0.0, view.now);
                    continue;
                }
            }
            if order.state == State::Missing {
                if order.cancel != Cancel::No {
                    continue;
                }
                if listed == Some(true) {
                    self.back(key, view.now);
                } else if view.now >= order.next_list() {
                    if !order.reading {
                        self.order(key).check_at = Some(view.now);
                    }
                    self.read_orders(key, view.now);
                }
                continue;
            }
            // The one that takes over is live once accepted, but still has to be shown.
            let not_shown = order.awaits_list();
            if order.list_after.is_none() && not_shown {
                self.ask_lists(key, view.now);
                continue;
            }
            let Some(after) = order.list_after else {
                continue;
            };
            if order.state != State::Unknown && !not_shown {
                continue;
            }
            // `after` never moves, so a list that takes longer than the next one's turn still
            // counts. The answer was there before the list was asked for, also in the same
            // millisecond.
            let asked_after =
                |from: f64, same: bool| move |at: f64| at > from || (same && at == from);
            let fresh = view
                .orders_read_at
                .is_some_and(asked_after(after, not_shown));
            let missing = listed == Some(false);
            if fresh && listed == Some(true) {
                self.guard.stops_dropped = 0;
                let order = self.order(key);
                order.state = State::Live;
                order.expires_at = None;
                order.shown = true;
                order.list_after = None;
                order.unproven = false;
                // The list gives neither its ID nor what filled since.
                if !not_shown || order.id.is_none() {
                    self.check(key, view.now, true);
                }
                continue;
            }
            // A list can lag behind the order, and so can a look-up. Both must miss it, the list
            // asked for last (lead, 2026-12-31).
            let late = view.now >= after + LIST_MS;
            // The first miss, not the last: a look-up that goes with each list and is answered
            // before it would otherwise always be the newer one.
            let missed = order.first_missed_at.zip(view.orders_read_at);
            let gone = fresh && missing && missed.is_some_and(|(missed, asked)| asked > missed);
            if gone && (late || !not_shown) {
                self.missing(key, MISSING_MS, view.now);
                continue;
            }
            if view.now >= order.next_list() {
                // One look-up with each list, not a round of them.
                if !order.reading && (missing || order.id.is_none()) {
                    self.order(key).check_at = Some(view.now);
                }
                self.read_orders(key, view.now);
            }
            if late && !std::mem::replace(&mut self.order(key).unproven, true) {
                self.stop_unproven(not_shown);
            }
        }
    }

    /// Whether a stop that the exchange never named can't arrive any more, and nothing shows it. It was
    /// to be refused after its expiry, the exchange's own time is well past that, and neither a list
    /// nor a look-up asked for since then has it. It could still rest, so this is no proof.
    fn is_expired(&mut self, key: Key, view: &View<'_>) -> bool {
        let reading_positions = self.reading_positions;
        let listed = self.listed(key, view);
        let order = self.order(key);
        let open = order.unanswered() || order.state == State::Missing;
        let Some(expires_at) = order.expires_at.filter(|_| open && order.id.is_none()) else {
            return false;
        };
        let due = order.proof_at.is_none_or(|at| view.now >= at);
        let Some(passed) = order.expired_at else {
            if view.exchange_said >= expires_at + EXPIRY_MARGIN_MS {
                if !order.reading {
                    order.expired_at = Some(view.now);
                    order.proof_at = None;
                    return self.is_expired(key, view);
                }
                return false;
            }
            // The answer to a read of the positions says what time it is there.
            if due {
                order.proof_at = Some(view.now + SHOW_MS);
                if !reading_positions {
                    self.read_positions();
                }
            }
            return false;
        };
        let since = |at: Option<f64>| at.is_some_and(|at| at > passed);
        if listed == Some(false) && since(view.orders_read_at) && since(order.missed_at) {
            return true;
        }
        if due {
            order.proof_at = Some(view.now + LIST_MS);
            if !order.reading {
                order.check_at = Some(view.now);
            }
            self.read_orders(key, view.now);
        }
        false
    }

    /// The trader decides whether the grid goes on: it paused for this (lead, 2026-12-31).
    fn nameless_settled(&mut self) {
        let paused = self.mode == Mode::Paused && self.reason == Some(StopReason::StopUnconfirmed);
        if paused && !self.any(Order::is_nameless) {
            self.tell(
                "The stop we couldn’t confirm is no longer on the exchange. You can resume the grid"
                    .into(),
            );
        }
    }

    /// Says once that a stop is taking long, and once how that ended. A stop that is given up or
    /// refused has its own message.
    fn tell_waiting(&mut self, view: &View<'_>) {
        let bare = self.unprotected();
        let base = self.symbol.split('-').next().unwrap_or_default().to_owned();
        if let Some(size) = self.guard.told_waiting {
            let open = |key: &Key| self.orders[key].state != State::Ended;
            if self.guard.stop_failed.is_some() || self.guard.markets.iter().any(open) {
                self.guard.told_waiting = None;
            } else if bare == 0.0 && (self.flat() || !self.replacement_unshown()) {
                self.guard.told_waiting = None;
                self.tell(if self.flat() {
                    format!("The grid no longer holds the {size} {base} that waited for a stop")
                } else {
                    format!("The stop for {size} {base} is confirmed")
                });
            }
            return;
        }
        let late = |key: &Key| {
            let stop = &self.orders[key];
            stop.unanswered() && !stop.unproven && view.now >= stop.asked_at + STOP_NOTICE_MS
        };
        // `held_back` says more, so nothing is added to that.
        if bare > 0.0 && !self.told_held_back && self.guard.stops.iter().any(late) {
            self.guard.told_waiting = Some(bare);
            self.tell(format!(
                "The stop for {bare} {base} isn’t confirmed yet. We’re checking"
            ));
        }
    }

    /// Both miss it, which is no proof: Hyperliquid says "unknown" about orders that rest. It is
    /// cancelled by its ID after `wait`, or as soon as [`Self::prove_missing`] says so.
    fn missing(&mut self, key: Key, wait: f64, now: f64) {
        if self.mark_missing(key, wait, now) {
            self.pause_for_nameless(key);
        }
    }

    /// The same without a pause, for one whose cancel can settle it at once. Says whether it wasn't
    /// missing before.
    fn mark_missing(&mut self, key: Key, wait: f64, now: f64) -> bool {
        let order = self.order(key);
        let at = order.prove_at.unwrap_or(f64::MAX).min(now + wait);
        order.prove_at = Some(at);
        if order.state == State::Missing {
            return false;
        }
        order.state = State::Missing;
        order.cancel = Cancel::No;
        order.lost_cancels = 0;
        order.unproven = false;
        order.list_after = None;
        order.listed_at = now;
        for later in self.guard.stops.clone() {
            self.order(later).stands_in |= later > key;
        }
        true
    }

    /// Until the exchange names it, or its end is proven without that, the grid waits, also beside
    /// another stop (lead, 2026-12-31).
    fn pause_for_nameless(&mut self, key: Key) {
        let nameless = self.orders[&key].id.is_none();
        let told = self.mode == Mode::Paused && self.reason == Some(StopReason::StopUnconfirmed);
        if nameless && !told {
            self.halt(
                StopReason::StopUnconfirmed,
                "We couldn’t confirm one of the grid’s stops. It may still be there, so the grid opens nothing until that is settled"
                    .into(),
            );
        }
    }

    /// Nothing is left for a stop to protect.
    fn needs_no_stop(&self) -> bool {
        self.flat() && !self.uncertain
    }

    /// A missing stop of a grid that has ended (contract, section 9; lead, 2027-01-01). Nothing is
    /// ever placed in its stead, so it is cancelled only if nothing needs it. Otherwise one that
    /// rests is the trader's from then on, and one that nothing shows is kept and looked for again
    /// when the position or the stops there change.
    fn settle_over(&mut self, key: Key, view: &View<'_>) {
        let order = &self.orders[&key];
        if order.state != State::Missing || order.theirs || order.cancel != Cancel::No {
            return;
        }
        // For its expiry, before which it can't be cancelled by its client ID.
        self.is_expired(key, view);
        let unneeded = self.unneeded(key, view);
        let listed = self.listed(key, view);
        let order = self.order(key);
        order.over.needed = unneeded == Some(false);
        if unneeded == Some(true) {
            order.over.quiet = None;
            if order.cancels_later(view.now) {
                return;
            }
            if order.id.is_some() {
                return self.cancel(key);
            }
            if order.goes_by_client_id(listed) {
                return self.cancel_by_client_id(key);
            }
        }
        if order.over.needed && (listed == Some(true) || order.over.open) {
            order.theirs = true;
            order.check_at = None;
            let stop = self.describe(key);
            self.tell(format!(
                "The grid has ended, but its stop ({stop}) still protects your position, so we left it. It is yours now: cancel it yourself once you don’t need it"
            ));
            return;
        }
        let around = (view.stops)().map(|stops| (view.live, stops));
        let order = self.order(key);
        if let Some(quiet) = &order.over.quiet {
            if Some(quiet) == around.as_ref() {
                return;
            }
            order.over.quiet = None;
            order.over.since = view.now;
        }
        if view.now >= order.next_list() {
            if !order.reading {
                order.check_at = Some(view.now);
            }
            self.read_orders(key, view.now);
            return;
        }
        let from = order.listed_at.max(order.over.since);
        let missed = listed != Some(true) && view.orders_read_at.is_some_and(|at| at >= from);
        if !order.over.needed || !missed || order.reading || order.check_at.is_some() {
            return;
        }
        order.over.quiet = around;
        if !std::mem::replace(&mut order.over.told, true) {
            let stop = self.describe(key);
            self.tell(format!(
                "The grid has ended, and we can’t confirm whether its stop ({stop}) is still there. No other stop covers your whole position, so check it"
            ));
        }
    }

    /// Whether nothing needs this stop of a grid that has ended: there is no position it could close
    /// and no level that could still open one, or a list of just now shows that other stops cover the
    /// whole position at least as tightly. `None` as long as that isn't known.
    fn unneeded(&self, key: Key, view: &View<'_>) -> Option<bool> {
        if !view.live_known {
            return None;
        }
        let half = self.market.amount_step / 2.0;
        if view.live < half {
            return Some(!self.rests());
        }
        let order = &self.orders[&key];
        let (_, closing) = self.sides();
        let slack = self.market.price_tick / 2.0;
        let as_tight = |stop: &OpenStop| match self.params.side {
            GridSide::Long => stop.price > order.price - slack,
            GridSide::Short => stop.price < order.price + slack,
        };
        // Two of the grid's own must not go because of each other.
        let goes = |stop: &OpenStop| {
            let same = |own: &Order| {
                own.id.as_ref() == Some(&stop.id)
                    || (own.client_id.is_some() && own.client_id == stop.client_id)
            };
            same(order) || self.any(|own| own.cancel != Cancel::No && same(own))
        };
        let others = (view.stops)()?;
        let covered: f64 = others
            .iter()
            .filter(|stop| stop.side == closing && as_tight(stop) && !goes(stop))
            .map(|stop| stop.size)
            .sum();
        if covered <= view.live - half {
            return Some(false);
        }
        let fresh = view
            .orders_read_at
            .is_some_and(|at| view.now < at + LIST_MS);
        fresh.then_some(true)
    }

    /// Its side, size, market and trigger price, for the trader.
    fn describe(&self, key: Key) -> String {
        let order = &self.orders[&key];
        let side = match self.sides().1 {
            OrderSide::Buy => "buy",
            OrderSide::Sell => "sell",
        };
        let size = match order.whole_position {
            true => "your whole position".to_owned(),
            false => order.amount.to_string(),
        };
        format!("{side} {size} on {} at {}", self.symbol, order.price)
    }

    /// The IDs of the stops this grid is cancelling, or has: they protect nothing any more.
    pub(crate) fn cancelling(&self) -> impl Iterator<Item = &str> {
        let going = self
            .orders
            .values()
            .filter(|order| order.cancel != Cancel::No);
        going.flat_map(|order| {
            [order.id.as_deref(), order.client_id.as_deref()]
                .into_iter()
                .flatten()
        })
    }

    /// A stop that may be there could close what is the trader's, or the grid is letting go of its
    /// position.
    fn unwanted(&self, view: &View<'_>) -> bool {
        self.shared || self.exceeded(view) || self.mode == Mode::Stopping { close: false }
    }

    /// Cancels the missing stops by their ID, always after another one was sent for them: two for a
    /// moment are fine, none is not (lead, 2026-12-31). As a rule the exchange has shown that one
    /// first. If the missing one can't wait for that, sending it is enough, also in this same step.
    /// Only without a place for another, or if none can be sent, it goes by itself.
    fn prove_missing(&mut self, view: &View<'_>) {
        for key in self.guard.stops.clone() {
            let order = &self.orders[&key];
            let listed = self.listed(key, view);
            let by_client_id = order.goes_by_client_id(listed);
            if order.state != State::Missing
                || (order.id.is_none() && !by_client_id)
                || listed == Some(true)
                || order.cancels_later(view.now)
            {
                continue;
            }
            // After a restart a list has to say first that it isn't there.
            let read = view.orders_read_at.is_some_and(|at| at >= order.asked_at);
            let due = read && order.prove_at.is_some_and(|at| view.now >= at);
            let shown = self.bare_of(true) == Some(0.0) && !self.taking_over();
            let waits = !(due || self.unwanted(view));
            if shown || (!waits && (self.sent_instead() || self.none_can_go())) {
                match by_client_id {
                    true => self.cancel_by_client_id(key),
                    false => self.cancel(key),
                }
            }
        }
    }

    /// What has no stop that is there has one on its way.
    fn sent_instead(&self) -> bool {
        let stops = self.guard.stops.iter().map(|key| &self.orders[key]);
        let sent: f64 = stops
            .filter(|stop| stop.unanswered() && stop.cancel == Cancel::No)
            .map(|stop| match stop.whole_position {
                true => f64::INFINITY,
                false => stop.amount,
            })
            .sum();
        let half = self.market.amount_step / 2.0;
        self.bare_of(true).is_some_and(|bare| bare < sent + half)
    }

    fn none_can_go(&self) -> bool {
        self.stops_full()
            || self.guard.stop_failed.is_some()
            || self.cannot_stop(self.shared_size())
    }

    /// A stop is missing, and the exchange hasn't shown the one in its place yet.
    fn replacement_unshown(&self) -> bool {
        let stops = || self.guard.stops.iter().map(|key| &self.orders[key]);
        let there = |stop: &Order| stop.unanswered() || stop.state == State::Live;
        let named = |stop: &Order| stop.state == State::Missing && stop.id.is_some();
        stops()
            .any(|stop| stop.stands_in && !stop.shown && there(stop) && stop.cancel == Cancel::No)
            || (stops().any(named) && self.bare_of(true) != Some(0.0))
    }

    /// Says so once that takes too long. The grid pauses, and can't be resumed before it is shown.
    fn await_replacement(&mut self, now: f64) {
        if !self.replacement_unshown() {
            self.unshown_since = None;
            self.told_unshown = false;
            return;
        }
        let since = *self.unshown_since.get_or_insert(now);
        if now < since + SHOWN_MS || std::mem::replace(&mut self.told_unshown, true) {
            return;
        }
        for key in self.guard.stops.clone() {
            let order = self.order(key);
            // Said now, so not again when its lists take too long.
            order.unproven |= order.awaits_list();
        }
        self.stop_unproven(true);
    }

    /// Whether the open orders have it: by its ID, or by its client ID while just one order has
    /// that, and is what the grid sent. An edit by the trader makes another one (lead, 2026-12-31).
    fn listed(&self, key: Key, view: &View<'_>) -> Option<bool> {
        let order = &self.orders[&key];
        let rows = (view.listed)(order.client_id.as_deref()?)?;
        match (&order.id, rows.as_slice()) {
            (Some(id), rows) => Some(rows.iter().any(|(row, _)| row == id)),
            (None, []) => Some(false),
            (None, [(_, content)]) => {
                (self.whose(key, Some(*content), false) == Whose::Grids).then_some(true)
            }
            (None, _) => None,
        }
    }

    /// Whether an order found by the client ID of a shared stop is the one the grid sent.
    fn whose(&self, key: Key, found: Option<Content>, triggered: bool) -> Whose {
        let Some(found) = found else {
            return Whose::Unclear;
        };
        let order = &self.orders[&key];
        let near = |one: f64, other: f64| (one - other).abs() <= 1e-9 * other.abs();
        // One for the whole position has no size of its own.
        let size = order.whole_position || near(found.amount, order.amount);
        if found.side != self.sides().1 || !size {
            Whose::Traders
        } else if triggered {
            // It no longer has a trigger price.
            Whose::Grids
        } else if !found.stop {
            // The exchange's own events name neither the kind nor the trigger price.
            Whose::Unclear
        } else if (found.price - order.price).abs() < self.market.price_tick / 2.0 {
            // The exchange may give the price slightly rounded. An edit moves it by a whole tick
            // (lead, 2026-12-31).
            Whose::Grids
        } else {
            Whose::Traders
        }
    }

    /// The trader edited it, so what is there now is theirs: the grid neither counts nor cancels it.
    /// What became of its own is not known, so it stays paused.
    fn traders(&mut self, key: Key, now: f64) {
        if !std::mem::replace(&mut self.order(key).theirs, true) && self.mode != Mode::Stopped {
            self.halt(
                StopReason::StopUnconfirmed,
                "One of the grid’s stops was changed outside the grid, so it is yours now and the grid leaves it alone. The grid can’t be resumed. Stop it, and start a new one"
                    .into(),
            );
        }
        self.missing(key, MISSING_MS, now);
        self.order(key).check_at = None;
    }

    /// It was there after all, so it counts again and goes with the others.
    fn back(&mut self, key: Key, now: f64) {
        let order = self.order(key);
        order.state = State::Live;
        order.expires_at = None;
        order.prove_at = None;
        order.unproven = false;
        order.shown = true;
        self.check(key, now, true);
    }

    fn stop_unproven(&mut self, takes_over: bool) {
        self.guard.told_waiting = None;
        let bare = self.unprotected();
        if bare > 0.0 && self.told_held_back {
            // Said already, about all of them.
        } else if bare > 0.0 {
            self.told_size = true;
            self.halt(
                StopReason::StopUnconfirmed,
                format!(
                    "{bare} of your position may have no stop: we couldn’t confirm the one the grid sent"
                ),
            );
        } else if self.exact() || takes_over {
            self.halt(
                StopReason::StopUnconfirmed,
                "We couldn’t confirm one of the grid’s stops".into(),
            );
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
            level.closes.retain(|other| *other != key);
        }
        self.guard.stops.retain(|other| *other != key);
        self.guard.markets.retain(|other| *other != key);
    }

    fn named(&mut self, key: Key, id: String, now: f64) {
        let order = self.order(key);
        if order.id.is_some() {
            return;
        }
        order.id = Some(id.clone());
        order.theirs = false;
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
            Role::Attached(_) | Role::Stop => {
                self.ledger.close(price, amount, self.fees.taker);
                let own = match role {
                    Role::Attached(index) => Some(index),
                    _ => None,
                };
                // Reduce-only at its full size, so it can close what others stand for.
                self.share_close(own, amount);
                self.end(true, StopReason::MaxLoss);
            }
            Role::Market { .. } => {
                self.ledger.close(price, amount, self.fees.taker);
                self.share_close(None, amount);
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

    /// Counts a close against the level it was for, then against fills without a stop of their
    /// own, then against any other.
    fn share_close(&mut self, first: Option<usize>, mut amount: f64) {
        let count = self.levels.len();
        let loose = (0..count).filter(|index| !self.attached_covers(*index));
        let order: Vec<usize> = first.into_iter().chain(loose).chain(0..count).collect();
        for index in order {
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
        let late = order.settled_at.is_some();
        if let (Role::Market { all }, true) = (role, unfilled) {
            // Counted as a try, so a close that never fills is not sent for ever.
            let retry = Placement::NotSent { retryable: true };
            self.market_failed(all, retry, "it didn’t fill", now);
        }
        let Role::Open(index) = role else {
            return;
        };
        let Some(attached) = self.levels[index].attached else {
            return;
        };
        // A level that turns out to be full after all kept its own stop.
        if self.order(attached).state == State::Ended && !late {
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

    /// The shared stop was refused, or could not be confirmed.
    fn stop_given_up(&self) -> bool {
        // Beside a missing one another may still go, if there is room.
        let lost = |key: &Key| {
            let stop = &self.orders[key];
            stop.is_lost() && (stop.state != State::Missing || self.stops_full())
        };
        self.guard.stop_failed.is_some() || self.guard.stops.iter().any(lost)
    }

    fn closes_rest(&self) -> bool {
        self.any(|order| matches!(order.role, Role::Close(_)) && order.state != State::Ended)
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
    /// One that is being cancelled no longer counts.
    fn attached_covers(&self, index: usize) -> bool {
        let stays = |key: Key| self.orders[&key].cancel == Cancel::No;
        self.attached_live(index)
            && self.full(index)
            && self.levels[index].attached.is_some_and(stays)
    }

    /// The level is full, and a read will soon say whether its own stop works.
    fn attached_unread(&self, index: usize) -> bool {
        self.full(index)
            && self.levels[index].attached.is_some_and(|key| {
                let stop = &self.orders[&key];
                let settled = matches!(stop.state, State::Live | State::Ended);
                !settled && stop.cancel == Cancel::No && stop.being_read()
            })
    }

    fn level_state(&self, index: usize) -> LevelState {
        match self.levels[index].open.map(|key| self.orders[&key].state) {
            None | Some(State::Ended) => LevelState::Ended,
            Some(State::Live) => LevelState::Resting,
            Some(State::Sending | State::Unknown | State::Missing) => LevelState::Unknown,
        }
    }

    /// What the grid holds that neither a level's own stop nor the shared one nor a close covers.
    /// Without `unread`, a level whose own stop is still being read is left out.
    fn bare_of(&self, unread: bool) -> Option<f64> {
        // A close counts from the moment it is sent. One for everything covers every level.
        let open = |order: &Order| order.state != State::Ended;
        if self.any(|order| order.role == Role::Market { all: true } && open(order)) {
            return Some(0.0);
        }
        let mut covered = 0.0;
        for key in &self.guard.stops {
            let stop = &self.orders[key];
            // One that is being cancelled for another doesn't count.
            if stop.state != State::Live || stop.cancel != Cancel::No {
                continue;
            }
            if !stop.whole_position {
                covered += (stop.amount - stop.filled).max(0.0);
            } else if !self.shared {
                // Whatever fills next is part of the position too. It is on its way out once
                // the user shares that.
                return Some(0.0);
            }
        }
        let markets = self.guard.markets.iter().map(|key| &self.orders[key]);
        covered += markets
            .filter(|order| open(order))
            .map(|order| order.amount - order.filled)
            .sum::<f64>();
        let loose = |index: &usize| {
            !self.attached_covers(*index) && (unread || !self.attached_unread(*index))
        };
        self.held_by(
            (0..self.levels.len()).filter(loose),
            covered + self.own_excess(),
        )
    }

    /// The part of a level's fill that may have no stop.
    fn bare(&self, index: usize) -> Option<f64> {
        let held = self.held(index);
        if self.attached_covers(index) || held == Some(0.0) {
            return Some(0.0);
        }
        Some(self.bare_of(true)?.min(held?))
    }

    /// What these levels hold, less `covered`.
    fn held_by(&self, levels: impl Iterator<Item = usize>, covered: f64) -> Option<f64> {
        let (filled, closed) = levels.fold((0.0, covered), |(filled, closed), index| {
            let level = &self.levels[index];
            (filled + level.filled, closed + level.closed)
        });
        uncovered(filled, closed, self.market.amount_step)
    }

    /// The size the shared stop should have, or 0 if no level needs it. While the position is
    /// only the grid's it is for all the grid holds: every stop has the same price, so too large
    /// does no harm, it is never too small because of a small part fill, and it also stands in
    /// for a level's own stop that fails. Once the user shares the position, or the grid lets it
    /// go, it is only for what no level's own stop covers (lead, 2026-12-30).
    fn shared_size(&self) -> Option<f64> {
        let all = 0..self.levels.len();
        let loose = |index: &usize| !self.attached_covers(*index) && !self.attached_unread(*index);
        let part = self.held_by(all.clone().filter(loose), 0.0);
        if self.exact() {
            return self.exact_size().map(|(size, _)| size);
        }
        if self.maybe_shared {
            return self.held_by(all.filter(loose), self.own_excess());
        }
        if part == Some(0.0) {
            return part;
        }
        self.held_by(all, 0.0)
    }

    /// The size of the shared stop once it may cover no more than the grid's part, and whether it
    /// also takes over for the levels' own stops that are too large. When the two together are
    /// under the minimum, those stay, and what they close beyond their own level counts for the
    /// others: the shared stop must not cover it a second time (lead, 2026-12-30).
    fn exact_size(&self) -> Option<(f64, bool)> {
        let loose = |index: &usize| !self.attached_covers(*index) && !self.attached_unread(*index);
        let all = 0..self.levels.len();
        let too_large = |index: &usize| self.own_too_large(*index);
        let with_own = self.held_by(all.clone().filter(|at| loose(at) || too_large(at)), 0.0)?;
        if !all.clone().any(|index| too_large(&index)) || !self.too_small(with_own) {
            return Some((with_own, true));
        }
        let rest = self.held_by(all.filter(loose), self.own_excess())?;
        Some((rest, false))
    }

    /// What the levels' own stops would close beyond what their levels hold.
    fn own_excess(&self) -> f64 {
        if !self.shared && !self.maybe_shared {
            return 0.0;
        }
        let all = 0..self.levels.len();
        all.filter(|index| self.own_exceeds(*index))
            .filter_map(|index| {
                let stop = &self.orders[&self.levels[index].attached?];
                Some(stop.amount - stop.filled - self.held(index)?)
            })
            .sum()
    }

    fn exact(&self) -> bool {
        self.shared || self.mode == Mode::Stopping { close: false }
    }

    fn held(&self, index: usize) -> Option<f64> {
        let level = &self.levels[index];
        uncovered(level.filled, level.closed, self.market.amount_step)
    }

    fn protection(&self, state: State) -> bool {
        let mut keys = self.guard.stops.iter().chain(&self.guard.markets);
        keys.any(|key| self.orders[key].state == state)
    }

    fn market(&self, state: State) -> bool {
        let mut keys = self.guard.markets.iter();
        keys.any(|key| self.orders[key].state == state)
    }

    fn stop_waits_for_answer(&self) -> bool {
        let mut stops = self.guard.stops.iter().map(|key| &self.orders[key]);
        stops.any(Order::unanswered)
    }

    /// Another shared stop is waiting for its answer, or is live and covers everything.
    fn other_stop_stands(&self) -> bool {
        self.stop_waits_for_answer()
            || (!self.live_stops().is_empty() && self.bare_of(false) == Some(0.0))
    }

    fn stops_full(&self) -> bool {
        let open = |key: &&Key| self.orders[key].keeps_place();
        self.guard.stops.iter().filter(open).count() >= OPEN_STOPS
    }

    /// A part has no stop and none may be sent now. After `wait` the grid pauses and names the
    /// size, while whatever it waits for is still being asked for (lead, 2026-12-30).
    fn held_back(&mut self, wait: f64, why: &str, now: f64) {
        let since = *self.held_back_since.get_or_insert(now);
        let bare = self.unprotected();
        if self.told_held_back || bare <= 0.0 || now < since + wait {
            return;
        }
        self.told_held_back = true;
        // `stop_unproven` has said it.
        if !self.told_size {
            self.told_size = true;
            self.halt(
                StopReason::StopUnconfirmed,
                format!("{bare} of your position may have no stop: {why}"),
            );
        }
    }

    /// Whether one stop more than `OPEN_STOPS` may go, to take over from live ones that leave a
    /// part without. Only while the position is just the grid's: there, one more at the same price
    /// closes nothing of the user's (lead, 2026-12-31).
    fn may_take_over(&self) -> bool {
        let open = |stop: &&Order| stop.keeps_place();
        let stops = self.guard.stops.iter().map(|key| &self.orders[key]);
        let open: Vec<&Order> = stops.filter(open).collect();
        open.len() == OPEN_STOPS
            && !self.exact()
            && !self.maybe_shared
            && !open
                .iter()
                .any(|stop| stop.takes_over && (stop.unanswered() || stop.state == State::Missing))
            && !self.live_stops().is_empty()
    }

    /// The exchange accepted the stop that takes over, but has not shown it yet. Until it has,
    /// the ones it replaces stay.
    fn taking_over(&self) -> bool {
        let live = self.live_stops();
        let mut live = live.iter().map(|(key, _)| &self.orders[key]);
        live.any(Order::not_shown)
    }

    /// Whether another shared stop must wait for the ones without an answer. While the position is
    /// only the grid's, two at the same price do no harm and a part without one does, so another
    /// goes after a while. In a shared one the second would also close what the user has, so the
    /// first must be proven absent (lead, 2026-12-30).
    fn stop_unanswered(&self, view: &View<'_>) -> bool {
        let stops = self.guard.stops.iter().map(|key| &self.orders[key]);
        let sent: Vec<f64> = stops
            .filter(|stop| stop.unanswered())
            .map(|stop| stop.asked_at)
            .collect();
        let last = sent.iter().copied().fold(f64::MIN, f64::max);
        !sent.is_empty() && (self.exact() || self.maybe_shared || view.now < last + STOP_ANSWER_MS)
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

    /// A stop of this size could be accepted and then refused when it fires.
    fn too_small(&self, amount: f64) -> bool {
        let least = (self.market).least_stop(self.params.side, self.plan.stop_price);
        amount < least - self.market.amount_step / 2.0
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
        sides(self.params.side)
    }

    // ---- decisions ----

    pub(crate) fn step(&mut self, view: &View<'_>) -> Vec<Effect> {
        self.writes_at = 0.0;
        if self.mode == Mode::Stopped {
            // All it still does is to get rid of the stops that may be there.
            self.settle_stops(view);
            self.run_checks(view.now);
        } else {
            self.settle_stops(view);
            self.settle_cancelled(view);
            self.run_checks(view.now);
            self.check_limits(view);
            self.check_position(view);
            self.maybe_shared = (self.uncertain && !self.positions_fresh) || self.exceeded(view);
            self.protect(view);
            self.prove_missing(view);
            self.await_replacement(view.now);
            if self.stops_first_until.is_none() {
                self.cancel_levels(view);
            } else if !self.stops_first(view.now) {
                let late = self
                    .stops_first_until
                    .take()
                    .is_some_and(|at| view.now >= at);
                // What was not found is warned about from here on.
                self.protect(view);
                for index in 0..self.levels.len() {
                    // The filled part has no working stop to lose, and must not grow.
                    if late && self.levels[index].filled > 0.0 && !self.full(index) {
                        self.levels[index].condemned = true;
                        self.cancel_open(index);
                    }
                }
                self.cancel_levels(view);
                let bare = self.unprotected();
                if late && bare > 0.0 {
                    self.tell(format!(
                        "{bare} of the grid’s position has no stop yet. The grid is still waiting for one"
                    ));
                }
            }
            // Opening orders go first: only they can add to the position.
            for index in 0..self.levels.len() {
                if self.stops_first_until.is_none() {
                    self.cancel_closes(index);
                }
                self.clear(index, view.live, view.now);
            }
            self.fit_stops(view);
            self.clear_stops(view.live);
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
            self.tell_waiting(view);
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
        let being_read = |index: usize| {
            let open = self.levels[index].open;
            open.is_some_and(|key| self.orders[&key].being_read())
                || (self.attached_unread(index) && self.bare(index) != Some(0.0))
        };
        (0..self.levels.len()).any(being_read)
            || (self.bare_of(false) != Some(0.0)
                && !self.stop_given_up()
                && !self.cannot_stop(self.shared_size()))
    }

    /// The nearest to the market first, as those fill first.
    fn cancel_levels(&mut self, view: &View<'_>) {
        let mut nearest: Vec<usize> = (0..self.levels.len()).collect();
        nearest.sort_by(|a, b| {
            let open = |index: &usize| self.plan.levels[*index].open;
            match self.params.side {
                GridSide::Long => open(b).total_cmp(&open(a)),
                GridSide::Short => open(a).total_cmp(&open(b)),
            }
        });
        for index in nearest {
            self.cancel_level(index, view);
        }
    }

    /// Cancelled levels that are still to be proven gone, from these.
    fn unproven(&self, keys: Vec<Key>) -> Vec<Key> {
        let open = |key: &Key| {
            (self.orders.get(key))
                .is_some_and(|order| order.state != State::Ended && !order.reading)
        };
        keys.into_iter().filter(open).collect()
    }

    /// Looks each up alone, a few at a time.
    fn check_alone(&mut self, keys: Vec<Key>, now: f64) {
        for key in self.unproven(keys) {
            let order = self.order(key);
            order.alone = true;
            order.check_at = Some(now);
        }
    }

    /// A few cancelled levels are looked up. Many share one fresh list of the open orders, which
    /// proves them gone, and then one read of their fills, which says what they bought. What those
    /// two don't settle is looked up alone.
    fn settle_cancelled(&mut self, view: &View<'_>) {
        let now = view.now;
        let Some(settle) = &self.settle else {
            let due = |order: &Order| {
                is_cancelled(order)
                    && !order.alone
                    && !order.reading
                    && order.state != State::Ended
                    && order.id.is_some()
                    && order.sent_at.is_some()
                    && order.check_at.is_some_and(|at| at <= now)
            };
            let orders = self.orders.iter().filter(|(_, order)| due(order));
            let keys: Vec<Key> = orders.map(|(key, _)| *key).collect();
            if keys.len() > LOOK_UPS {
                for key in &keys {
                    self.order(*key).check_at = None;
                }
                self.settle = Some(Settle {
                    keys,
                    asked: now,
                    listed: false,
                });
                self.effects.push(Effect::ReadOrders);
            }
            return;
        };
        let (asked, listed) = (settle.asked, settle.listed);
        // One asked for in the same millisecond is still newer than the cancel's answer.
        let fresh = view.orders_read_at.is_some_and(|at| at >= asked);
        if listed || !fresh {
            if now >= asked + SETTLE_MS {
                let keys = self.settle.take().expect("just seen").keys;
                self.check_alone(keys, now);
            }
            return;
        }
        let keys = self.settle.take().expect("just seen").keys;
        let mut gone = Vec::new();
        for key in self.unproven(keys) {
            let order = &self.orders[&key];
            let (id, filled) = (order.id.clone(), order.filled);
            // By client ID, so one that the trader edited since counts as open.
            let listed = order.client_id.as_deref().and_then(|id| (view.listed)(id));
            match listed.map(|ids| !ids.is_empty()) {
                Some(false) => gone.push(key),
                Some(true) => {
                    let found = Found {
                        id: id.expect("only those with an ID are settled together"),
                        status: Status::Open,
                        filled,
                        // Not a stop, so nobody asks what it is for.
                        content: None,
                        triggered: false,
                        attached: Vec::new(),
                        stop_client_id: None,
                    };
                    self.observe(key, found, now);
                }
                None => self.check_alone(vec![key], now),
            }
        }
        if gone.is_empty() {
            return;
        }
        let orders = gone.iter().map(|key| &self.orders[key]);
        let from = (orders.clone()).filter_map(|order| order.sent_at);
        let from = (from.fold(now, f64::min) - CLOCK_MARGIN_MS).max(1.0);
        let ids = orders.filter_map(|order| order.id.clone()).collect();
        self.settle = Some(Settle {
            keys: gone,
            asked,
            listed: true,
        });
        self.effects.push(Effect::ReadFills { ids, from });
    }

    /// What the cancelled levels `asked` for filled, by order ID, or `None` if the read failed.
    pub(crate) fn fills_read(
        &mut self,
        asked: &[String],
        fills: Option<HashMap<String, f64>>,
        now: f64,
    ) {
        // An answer that came too late is not for the levels settled now.
        let names = |key: &Key| {
            let order = self.orders.get(key);
            order.is_none_or(|order| order.id.as_ref().is_some_and(|id| asked.contains(id)))
        };
        let Some(settle) = self
            .settle
            .take_if(|settle| settle.listed && settle.keys.iter().all(names))
        else {
            return;
        };
        let Some(fills) = fills else {
            self.check_alone(settle.keys, now);
            return;
        };
        let half = self.market.amount_step / 2.0;
        for key in self.unproven(settle.keys) {
            let order = &self.orders[&key];
            let id = order.id.as_ref().expect("asked for by ID");
            let total = fills.get(id).copied().unwrap_or_default();
            // The read knows less than the grid does, so it proves nothing.
            if total < order.filled - half {
                self.check_alone(vec![key], now);
                continue;
            }
            self.filled(key, total, None, now);
            self.ended(key, now);
            self.order(key).settled_at = Some(now);
        }
    }

    fn run_checks(&mut self, now: f64) {
        // Cancelled levels are looked up a few at a time, as many accounts share the exchange's
        // request limit. Each answer makes room for the next.
        let reading = |order: &&Order| order.reading && is_cancelled(order);
        let mut room = LOOK_UPS.saturating_sub(self.orders.values().filter(reading).count());
        let due: Vec<Key> = self
            .orders
            .iter()
            .filter(|(_, order)| !order.reading && order.check_at.is_some_and(|at| at <= now))
            .filter(|(_, order)| {
                if !is_cancelled(order) {
                    return true;
                }
                let fits = room > 0;
                room = room.saturating_sub(1);
                fits
            })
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
        if self.mode != Mode::Stopped
            && self.uncertain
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

    /// Gives the fills without a live stop the shared one, and cancels a level that lost its own.
    fn protect(&mut self, view: &View<'_>) {
        if self.closing() {
            return;
        }
        if self.bare_of(false) != Some(0.0) {
            self.stop_bare(view);
        } else {
            self.held_back_since = None;
            self.told_held_back = false;
            self.told_size = false;
        }
        // A stop that cannot be placed must not keep the bare remainder resting.
        let failed = self.guard.stop_failed.is_some();
        for index in 0..self.levels.len() {
            let bare = self.bare(index);
            if !self.attached_gone(index) {
                self.levels[index].condemned |= failed && bare != Some(0.0) && !self.full(index);
                continue;
            }
            match stop_gone(self.level_state(index), bare) {
                MissingStop::ConfirmedCancel | MissingStop::PlaceStop => {}
                MissingStop::CancelUnprotectedLevel => {
                    if !self.levels[index].condemned {
                        self.levels[index].condemned = true;
                        // Its stop goes with it when the grid cancels it.
                        let leaves = |key: Key| self.orders[&key].cancel != Cancel::No;
                        if !self.levels[index].open.is_some_and(leaves) {
                            let open = self.plan.levels[index].open;
                            self.tell(format!(
                                "The level at {open} lost its stop, so it is being cancelled"
                            ));
                        }
                    }
                }
                MissingStop::PlaceStopThenCancelLevel => self.levels[index].condemned |= failed,
            }
        }
    }

    /// Leaves one shared stop of the right size. A new one always goes in first, and the old one
    /// is cancelled only once that is live, so the fills are never without (lead, 2026-12-30).
    fn fit_stops(&mut self, view: &View<'_>) {
        // While fills may be missing, what the grid holds is not known.
        let open = |key: &Key| self.orders[key].state != State::Ended;
        if self.closing() || self.uncertain || self.guard.markets.iter().any(open) {
            return;
        }
        if self.taking_over() {
            self.keep_shown_stops(view);
            return;
        }
        if self.exact() {
            self.fit_exactly(view);
        } else {
            self.enlarge_stop(view);
        }
    }

    /// The user added while the stop that takes over isn't shown yet, so together they could close
    /// part of what is theirs. That one goes, and what the exchange has shown stays (lead,
    /// 2026-12-31).
    fn keep_shown_stops(&mut self, view: &View<'_>) {
        if !self.shared && !self.exceeded(view) {
            return;
        }
        let live = self.live_stops();
        let new = |key: &Key| self.orders[key].not_shown();
        let (new, shown): (Vec<Key>, Vec<Key>) = live.iter().map(|(key, _)| *key).partition(new);
        // One sent for just the part without a stop closes nothing of the trader's.
        let levels = (0..self.levels.len()).filter(|index| !self.attached_covers(*index));
        let held = self.held_by(levels, 0.0).unwrap_or(0.0);
        let sent: f64 = live.iter().map(|(_, size)| size).sum();
        if !shown.is_empty() && sent >= held + self.market.amount_step / 2.0 {
            for key in new {
                self.cancel(key);
            }
        }
    }

    /// The shared stops that are live and stay, smallest first, with what each still closes.
    fn live_stops(&self) -> Vec<(Key, f64)> {
        let left = |stop: &Order| match stop.whole_position {
            true => f64::INFINITY,
            false => stop.amount - stop.filled,
        };
        let mut live: Vec<(Key, f64)> = self
            .guard
            .stops
            .iter()
            .map(|key| (*key, &self.orders[key]))
            .filter(|(_, stop)| stop.state == State::Live && stop.cancel == Cancel::No)
            .map(|(key, stop)| (key, left(stop)))
            .collect();
        live.sort_by(|(_, one), (_, other)| one.total_cmp(other));
        live
    }

    /// The position is only the grid's: the largest stays, and the others go once it covers
    /// without them.
    fn enlarge_stop(&mut self, view: &View<'_>) {
        let half = self.market.amount_step / 2.0;
        let live = self.live_stops();
        let Some((&(_, largest), smaller)) = live.split_last() else {
            return;
        };
        let loose = (0..self.levels.len()).filter(|index| !self.attached_covers(*index));
        let Some(needed) = self.held_by(loose, 0.0) else {
            return;
        };
        let mut rest: f64 = live.iter().map(|(_, size)| size).sum();
        for (key, size) in smaller {
            // The whole position needs no other. Otherwise the ones left must be enough.
            if largest.is_finite() && rest - size < needed - half {
                continue;
            }
            self.cancel(*key);
            rest -= size;
        }
        let Some(size) = self.shared_size() else {
            return;
        };
        if self.mode == Mode::Running
            && largest < size - half
            && self.bare_of(false) == Some(0.0)
            && !self.stop_paced(view)
            && self.may_tidy(view)
        {
            self.replace_stop(size, view);
        }
    }

    /// A full level's own stop that was never found may be there, and would then be one too many
    /// once the user shares the position. An extra stop is better than none (lead, 2026-12-28),
    /// but it is looked for once more first.
    fn look_again(&mut self, view: &View<'_>) -> bool {
        let lost = |index: &usize| {
            let level = &self.levels[*index];
            let lost = |key: Key| self.orders[&key].is_lost();
            self.shared
                && !level.looked_again
                && self.full(*index)
                && level.attached.is_some_and(lost)
        };
        let again: Vec<usize> = (0..self.levels.len()).filter(lost).collect();
        for index in &again {
            let level = &mut self.levels[*index];
            level.looked_again = true;
            let key = level.attached.expect("it is lost");
            // One read more, not a new round of them.
            self.order(key).check_at = Some(view.now);
        }
        self.run_checks(view.now);
        !again.is_empty()
    }

    /// That is too large, as the user shares the position.
    fn own_too_large(&self, index: usize) -> bool {
        self.shared && self.own_exceeds(index)
    }

    /// A level's own stop is for more than the level still holds, as part of it was closed.
    fn own_exceeds(&self, index: usize) -> bool {
        let left = |key: Key| self.orders[&key].amount - self.orders[&key].filled;
        let stop = self.levels[index].attached.map(left);
        let held = self.held(index).filter(|held| *held > 0.0);
        self.attached_covers(index)
            && held
                .zip(stop)
                .is_some_and(|(held, stop)| stop > held + self.market.amount_step / 2.0)
    }

    /// A stop for more than the grid's part would close what the user has, or adds later.
    fn fit_exactly(&mut self, view: &View<'_>) {
        let half = self.market.amount_step / 2.0;
        let levels = 0..self.levels.len();
        // Until its own stop is read, a level may need the one that stands.
        if levels.clone().any(|index| self.attached_unread(index)) {
            return;
        }
        if self.look_again(view) {
            return;
        }
        let mut own: Vec<usize> = levels.filter(|index| self.own_too_large(*index)).collect();
        let Some((size, takes_over)) = self.exact_size() else {
            return;
        };
        if !takes_over {
            for index in own.drain(..) {
                if !std::mem::replace(&mut self.levels[index].told_too_large, true) {
                    let held = self.held(index).unwrap_or_default();
                    self.tell_too_large(held, "That is too small for a stop of its own.");
                }
            }
        }
        let live = self.live_stops();
        if size == 0.0 || (self.shared && self.too_small(size)) {
            if size > 0.0 {
                self.tell_bare();
            }
            for (key, _) in live {
                self.cancel(key);
            }
            return;
        }
        let kept = live.iter().find(|(_, left)| (left - size).abs() < half);
        if let Some((kept, _)) = kept {
            for (key, _) in &live {
                if key != kept {
                    self.cancel(*key);
                }
            }
            for index in own {
                self.cancel(self.levels[index].attached.expect("it is too large"));
            }
        } else if self.too_small(size) {
            // The grid is letting go of a position that is only its own. What stands covers it.
            if live
                .iter()
                .any(|(_, left)| left.is_finite() && *left > size)
            {
                self.tell_stop_too_large(size, "That is too small for a stop of its own.");
            }
        } else if self.bare_of(false) == Some(0.0) {
            self.replace_stop(size, view);
        }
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

    /// Moving closing orders and enlarging a stop that covers leave one command for each level,
    /// so a fill without a stop never waits behind them.
    fn may_tidy(&mut self, view: &View<'_>) -> bool {
        self.may_send(self.levels.len(), view)
    }

    /// Whether a larger stop must wait, as one stands for part of the fills. It does not wait
    /// once a level is about to be cancelled, or has lost its own.
    fn stop_paced(&mut self, view: &View<'_>) -> bool {
        let leaving = |index: usize| {
            self.level_state(index) != LevelState::Ended
                && (self.levels[index].condemned || self.attached_gone(index))
        };
        let may_wait = self.mode == Mode::Running
            && !self.live_stops().is_empty()
            && !(0..self.levels.len()).any(leaving);
        may_wait && (view.now < self.guard.rests_until || !self.may_send(0, view))
    }

    fn replace_stop(&mut self, size: f64, view: &View<'_>) {
        // One that has no answer may be live, so no second one is sent.
        if self.guard.replace_failed
            || self.stops_full()
            || view.now < self.guard.protect_at
            || self.protection(State::Sending)
            || self.protection(State::Unknown)
        {
            return;
        }
        let key = self.send_stop(size, view);
        self.order(key).replaces = true;
    }

    fn send_stop(&mut self, size: f64, view: &View<'_>) -> Key {
        let key = self.send(Role::Stop, self.plan.stop_price, size, view);
        self.guard.stops.push(key);
        self.guard.rests_until = view.now + STOP_RESTS_MS;
        key
    }

    /// The old stop stays, so nothing is closed and nothing more is paused.
    fn replacement_failed(&mut self, placement: Placement, size: f64, reason: &str, now: f64) {
        match separate_stop(placement, self.guard.stop_retries, Some(0.0)) {
            StopAction::Retry => {
                self.guard.protect_at = now + stop_retry_ms(placement, self.guard.stops_expired);
                self.guard.stop_retries += 1;
            }
            StopAction::LookUp => {}
            _ => {
                self.guard.replace_failed = true;
                let half = self.market.amount_step / 2.0;
                let too_large = |(_, left): &(Key, f64)| *left > size + half;
                if self.exact()
                    && (self.live_stops().iter().any(too_large)
                        || (0..self.levels.len()).any(|index| self.own_too_large(index)))
                {
                    self.tell_stop_too_large(
                        size,
                        &format!("A smaller stop wasn’t placed: {reason}"),
                    );
                }
            }
        }
    }

    fn tell_stop_too_large(&mut self, held: f64, why: &str) {
        if !std::mem::replace(&mut self.guard.told_too_large, true) {
            self.tell_too_large(held, why);
        }
    }

    fn tell_too_large(&mut self, held: f64, why: &str) {
        self.tell(format!(
            "One of the grid’s stops is for more than the {held} it protects, so it can also close part of what you added. {why}"
        ));
    }

    /// What the grid holds that no stop or close covers, over all its levels.
    fn unprotected(&self) -> f64 {
        let bare = self.bare_of(true).unwrap_or(self.ledger.size);
        to_step(bare, self.market.amount_step, Round::Nearest)
    }

    fn tell_bare(&mut self) {
        if !std::mem::replace(&mut self.guard.told_bare, true) {
            let bare = self.shared_size().unwrap_or(self.ledger.size);
            self.tell(format!(
                "{bare} of the grid’s position has no stop. It is too small for a stop of its own, and one for the whole position would also close what you added"
            ));
        }
    }

    fn stop_bare(&mut self, view: &View<'_>) {
        if self.market(State::Sending) || view.now < self.guard.protect_at {
            return;
        }
        if self.guard.triggered {
            if !self.positions_fresh {
                if !self.reading_positions && self.read_positions_at <= view.now {
                    self.read_positions();
                }
                self.held_back(LIST_MS, "we’re still reading your position", view.now);
                return;
            }
            // It closed the position, and its fill is still to be booked.
            if view.live < self.market.amount_step / 2.0 {
                return;
            }
            self.guard.triggered = false;
        }
        if self.guard.stop_failed.is_some() {
            if !self.protection(State::Sending) {
                self.close_bare(view);
            }
            return;
        }
        let takes_over = self.may_take_over();
        if self.stops_full() && !takes_over {
            self.held_back(STOP_ANSWER_MS, UNCONFIRMED, view.now);
            return;
        }
        if self.stop_unanswered(view) || self.stop_paced(view) {
            return;
        }
        // While part of it is being closed at market, a stop is only for the rest.
        let open = |key: &Key| self.orders[key].state != State::Ended;
        let size = if self.guard.markets.iter().any(open) {
            self.bare_of(false)
        } else {
            self.shared_size()
        };
        match protect_after_cancel(size, self.market(State::Unknown)) {
            AfterCancel::Covered => {}
            AfterCancel::PlaceStop { .. } if self.cannot_stop(size) => self.tell_bare(),
            // It would cover the whole position, which may hold more than the grid's part.
            // `check_position` settles that first.
            AfterCancel::PlaceStop { size } if self.too_small(size) && self.maybe_shared => {
                self.held_back(LIST_MS, "we’re still reading your position", view.now);
            }
            // One for the whole position still covers, so nothing is closed if this one fails.
            AfterCancel::PlaceStop { size }
                if self.live_stops().iter().any(|stop| stop.1.is_infinite()) =>
            {
                if !self.look_again(view) {
                    self.replace_stop(size, view);
                }
            }
            AfterCancel::PlaceStop { size } => {
                self.held_back_since = None;
                let missing = |key: &Key| self.orders[key].state == State::Missing;
                let instead = self.guard.stops.iter().any(missing);
                let key = self.send_stop(size, view);
                let order = self.order(key);
                (order.takes_over, order.stands_in) = (takes_over, instead);
                // Whatever else this step sends can wait.
                let place = self.effects.pop().expect("just sent");
                self.effects.insert(0, place);
            }
            // After a restore every stop is unknown until it is read, so look first.
            AfterCancel::PauseAndWarn if self.stops_first_until.is_some() => {}
            AfterCancel::PauseAndWarn => {
                if self.reason != Some(StopReason::StopUnconfirmed) {
                    self.halt(
                        StopReason::StopUnconfirmed,
                        "Your position may have no stop: an earlier close has no answer yet".into(),
                    );
                }
            }
        }
    }

    /// The stop was refused, so the fills without one are closed instead.
    fn close_bare(&mut self, view: &View<'_>) {
        if !self.guard.close_due
            || self.protection(State::Unknown)
            || (self.guard.cancel_closes && self.closes_rest())
        {
            return;
        }
        let size = self.closable(self.bare_of(false).unwrap_or(0.0), view.live);
        if size > 0.0 {
            let key = self.send(Role::Market { all: false }, self.price(view), size, view);
            self.guard.markets.push(key);
        }
    }

    fn price(&self, view: &View<'_>) -> f64 {
        view.quote.map_or(self.plan.stop_price, |quote| quote.mark)
    }

    fn cancel_closes(&mut self, index: usize) {
        if self.leaving {
            return;
        }
        let level = &self.levels[index];
        if self.mode != Mode::Running || self.guard.cancel_closes {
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
            || view.now < self.cancels_at
        {
            return;
        }
        // The filled part gets the shared stop first. A loss close does not wait for it, nor
        // does a level whose own stop is gone, since filling on would only add to the risk.
        if !self.closing()
            && !self.attached_gone(index)
            && !self.full(index)
            && self.bare(index) != Some(0.0)
        {
            if self.cannot_stop(self.shared_size()) {
                self.tell_bare();
            } else if !self.stop_given_up() {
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
        let may_be_there =
            order.role == Role::Stop && matches!(order.state, State::Missing | State::Unknown);
        if !(order.state == State::Live || may_be_there) || order.cancel != Cancel::No {
            return;
        }
        let Some(id) = order.id.clone() else {
            return;
        };
        order.cancel = Cancel::Sent;
        let reduces = !matches!(order.role, Role::Open(_));
        self.effects.push(Effect::Cancel { key, id, reduces });
    }

    fn cancel_by_client_id(&mut self, key: Key) {
        let order = self.order(key);
        let Some(id) = order.client_id.clone() else {
            return;
        };
        order.cancel = Cancel::Sent;
        self.effects.push(Effect::Cancel {
            key,
            id,
            reduces: true,
        });
    }

    /// Removes the stops of a level that holds nothing, then frees it to open again.
    fn clear(&mut self, index: usize, live: f64, now: f64) {
        if self.uncertain {
            return;
        }
        let level = &self.levels[index];
        if level.open.is_none() || self.level_state(index) != LevelState::Ended {
            return;
        }
        let settled = level.open.and_then(|key| self.orders[&key].settled_at);
        if settled.is_some_and(|at| now < at + LATE_FILL_MS) {
            return;
        }
        let attached = level.attached;
        if self.held(index) != Some(0.0) {
            return;
        }
        if level
            .closes
            .iter()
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
        if let Some(key) = attached {
            self.cancel(key);
            if self.orders[&key].state != State::Ended {
                return;
            }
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
        for key in done.open.into_iter().chain(attached).chain(done.closes) {
            self.retire(key);
        }
    }

    fn retire(&mut self, key: Key) {
        if let Some(order) = self.orders.remove(&key) {
            if self.ended.len() == KEPT_ENDED_ORDERS {
                self.ended.pop_front();
            }
            self.ended.push_back(order);
        }
    }

    /// Removes the shared stop once the grid holds nothing: it would close what the user opens
    /// next. The first fill after that gets a new one.
    fn clear_stops(&mut self, live: f64) {
        let ended = |key: &Key| self.orders[key].state == State::Ended;
        if self.uncertain || (self.guard.stops.is_empty() && self.guard.markets.is_empty()) {
            return;
        }
        if self.held_by(0..self.levels.len(), 0.0) != Some(0.0) {
            let gone = |key: &Key| ended(key) && !self.orders[key].being_read();
            let old: Vec<Key> = self.guard.stops.iter().copied().filter(gone).collect();
            for key in &old[..old.len().saturating_sub(KEPT_ENDED_STOPS)] {
                self.guard.stops.retain(|other| other != key);
                self.retire(*key);
            }
            return;
        }
        // A loss close removes stops only after a fresh flat read, and once no level is left
        // that could still fill.
        if self.closes_rest()
            || !self.guard.markets.iter().all(ended)
            || (self.closing() && (!self.proven_flat(live) || self.rests()))
        {
            return;
        }
        for key in self.guard.stops.clone() {
            // `settle_stops` cancels a missing one, again and again if it must.
            if self.orders[&key].state == State::Live {
                self.cancel(key);
            }
        }
        let settled = |key: &Key| {
            let stop = &self.orders[key];
            stop.state == State::Missing || (stop.state == State::Ended && !stop.being_read())
        };
        if self.guard.stops.iter().all(settled) {
            let done = std::mem::take(&mut self.guard);
            for key in done.stops.into_iter().chain(done.markets) {
                // It may still be there, and would close what the user opens next.
                if self.orders[&key].keeps_place() {
                    self.guard.stops.push(key);
                } else {
                    self.retire(key);
                }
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
        let open = |key: &Key| self.orders[key].state != State::Ended;
        if view.now < level.retry_at
            || self.guard.cancel_closes
            || self.guard.markets.iter().any(open)
        {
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
        let wanted = level.filled - level.closed;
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
        let taken: f64 = self.levels.iter().map(|level| resting(&level.closes)).sum();
        let price = self.plan.levels[index].close;
        let size = self.closable(wanted, view.live - (taken - rests));
        let least = self.market.least_order(price);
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
        if self.bare_of(true) != Some(0.0) || self.replacement_unshown() {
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
        let closes_rest = self.closes_rest();
        // One close at a time, and none after one whose outcome is unknown.
        if self
            .any(|order| matches!(order.role, Role::Market { .. }) && order.state != State::Ended)
            || self.close_given_up
            || view.now < self.close_retry_at
            || (self.close_after_closes && closes_rest)
        {
            return;
        }
        let size = self.closable(self.ledger.size, view.live);
        if size > 0.0 {
            self.close_after_closes = false;
            let key = self.send(Role::Market { all: true }, self.price(view), size, view);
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
            let retrying = self.guard.protect_at > view.now;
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
                self.finish_flat(view.live, view.now);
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
                let listed = |id: &String| (view.listed)(id.as_str());
                let listed = order.client_id.as_ref().and_then(listed);
                order.id.is_none() && listed.is_some_and(|rows| rows.is_empty())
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

    /// Whether a stop may still be there although the grid has ended. It is remembered and
    /// cancelled until the exchange proves its end (lead, 2026-12-31).
    pub(crate) fn has_missing(&self) -> bool {
        self.any(|order| order.state == State::Missing && !order.theirs)
    }

    /// Whether the cancel of such a stop is due or out, so that its answer is worth waiting for.
    pub(crate) fn proves_missing(&self) -> bool {
        self.any(|order| {
            let left = order.theirs || order.over.needed;
            order.state == State::Missing && order.id.is_some() && !left
        })
    }

    fn stopped(&mut self, lost_stop: bool) {
        let closing = self.closing();
        // From here on they are all missing: looked for, and cancelled by ID, until that is proven.
        for key in self.guard.stops.clone() {
            let order = self.order(key);
            let unwanted = order.cancel != Cancel::No || (closing && order.id.is_none());
            let doubtful =
                order.state == State::Unknown || (order.state == State::Live && unwanted);
            if doubtful {
                order.state = State::Missing;
                order.cancel = Cancel::No;
                order.list_after = None;
            }
        }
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
    fn finish_flat(&mut self, live: f64, now: f64) {
        for index in 0..self.levels.len() {
            self.clear(index, live, now);
        }
        self.clear_stops(live);
    }

    fn proven_flat(&self, live: f64) -> bool {
        self.positions_fresh && live.abs() < self.market.amount_step / 2.0
    }

    fn send(&mut self, role: Role, price: f64, amount: f64, view: &View<'_>) -> Key {
        let (opening, reducing) = self.sides();
        let open = matches!(role, Role::Open(_));
        let stop = role == Role::Stop;
        let mut client_id = (view.mint)();
        if stop && self.bare_of(false) != Some(0.0) {
            // What it is for has no stop yet, so the venue lets it wait for less long.
            client_id = safe_cex_engine::client_order_id::first_stop_id(&client_id);
        }
        // Then a lost command can't place it later. Without the exchange's own time it gets none.
        // Nor after two in a row that came too late: the clocks are apart or the connection is slow, and
        // a stop without an expiry would have gone through (lead, 2026-12-31).
        let expires = stop && self.guard.stops_expired < EXPIRED_STOPS;
        let expires_at =
            (view.exchange_now.filter(|_| expires)).map(|at| (at + STOP_LIFE_MS).ceil());
        if let Some(at) = expires_at {
            safe_cex_engine::client_order_id::set_expiry(&client_id, at as u64);
        }
        // A stop worth less than the minimum can be accepted and then refused when it fires,
        // so only one for the whole position is sure to work (contract, section 12).
        let whole = stop && self.too_small(amount);
        let kind = match role {
            Role::Open(_) | Role::Close(_) => OrderType::Limit,
            Role::Attached(_) | Role::Stop | Role::Leftover => OrderType::StopLoss,
            Role::Market { .. } => OrderType::Market,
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
            unsent_cancels: 0,
            check_at: None,
            reading: false,
            read_again: false,
            rested: false,
            whole_position: whole,
            replaces: false,
            takes_over: false,
            stands_in: false,
            shown: false,
            asked_at: view.now,
            sent_at: Some(view.now),
            alone: false,
            settled_at: None,
            list_after: None,
            listed_at: 0.0,
            lists: 0,
            missed_at: None,
            first_missed_at: None,
            prove_at: None,
            expires_at,
            expired_at: None,
            proof_at: expires_at.map(|_| view.now + STOP_LIFE_MS + EXPIRY_MARGIN_MS),
            answered: false,
            theirs: false,
            unproven: false,
            over: Over::default(),
        });
        self.effects.push(Effect::Place {
            order: Box::new(order),
        });
        key
    }

    /// When something is due with no event to bring it.
    pub(crate) fn wake_at(&self, now: f64) -> Option<f64> {
        let checks = self
            .orders
            .values()
            .filter(|order| !order.reading)
            .filter_map(|order| order.check_at);
        if self.mode == Mode::Stopped {
            let missing = self.orders.values();
            let missing = missing
                .filter(|order| order.state == State::Missing && order.cancel == Cancel::No)
                .filter(|order| !order.theirs && order.over.quiet.is_none())
                .flat_map(|order| [Some(order.next_list()), order.prove_at, order.proof_at]);
            return checks
                .chain(missing.flatten())
                .filter(|at| *at > now)
                .min_by(f64::total_cmp);
        }
        let levels = self
            .levels
            .iter()
            .flat_map(|level| [level.retry_at, level.close_rests_until]);
        let stops = self.guard.stops.iter().map(|key| &self.orders[key]);
        let stops = stops
            .filter(|stop| stop.unanswered() || stop.awaits_list() || stop.state == State::Missing)
            .flat_map(|stop| {
                let asks = stop.list_after.is_some() || stop.state == State::Missing;
                let listed = asks.then(|| stop.next_list());
                let late = stop
                    .list_after
                    .map(|after| after + LIST_MS)
                    .or(stop.prove_at);
                [
                    Some(stop.asked_at + STOP_ANSWER_MS),
                    Some(stop.asked_at + STOP_NOTICE_MS),
                    listed,
                    late,
                    stop.proof_at,
                ]
            });
        let duration = self
            .settings
            .duration_ms
            .map(|duration| self.started_at + duration);
        let grace = self.mismatch_since.map(|since| since + POSITION_GRACE_MS);
        let unshown = self.unshown_since.map(|since| since + SHOWN_MS);
        checks
            .chain(levels)
            .chain([
                self.paced_until,
                self.closes_paced_until,
                self.guard.protect_at,
                self.guard.rests_until,
                self.writes_at,
                self.cancels_at,
                self.close_retry_at,
                self.read_positions_at,
            ])
            .chain(duration)
            .chain(grace)
            .chain(unshown)
            .chain(stops.flatten())
            .chain(self.stops_first_until)
            .chain(self.settle.iter().map(|settle| settle.asked + SETTLE_MS))
            .chain(
                (self.orders.values()).filter_map(|order| Some(order.settled_at? + LATE_FILL_MS)),
            )
            .chain(
                self.held_back_since
                    .into_iter()
                    .flat_map(|since| [since + STOP_ANSWER_MS, since + LIST_MS]),
            )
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
                let bare = self.bare(index) != Some(0.0);
                json!({
                    "open": prices.open,
                    "close": prices.close,
                    "state": state,
                    "filled": level.filled,
                    "closed": level.closed,
                    // What the shared stop covers is protected, whatever became of its own.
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
            "unresolved": ids(&|order| matches!(order.state, State::Unknown | State::Missing)),
        })
    }
}
