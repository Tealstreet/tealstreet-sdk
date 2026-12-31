//! What the account stream did not show (TEAL-1447): how an order that left the open orders
//! ended, and the trades behind fills it did not report. Every trade is announced through the
//! ledger the stream's own executions use, so an amount both report is announced once.
use crate::account::{Request, terminal};
use crate::history::OrderTrade;
use crate::{Bitrue, Job, Pending};
use safe_cex_engine::backoff::Backoff;
use safe_cex_engine::execution::{
    ExecutionRounding, PricedInterval, QuantityInterval, scaled_quantity,
};
use safe_cex_engine::json::ArrayAt;
use safe_cex_engine::log::code;
use safe_cex_engine::model::{OrderSide, OrderStatus, PositionSide};
use safe_cex_engine::{Cx, Fill, Level, Method, TimerId, num, url};
use std::collections::{HashMap, HashSet, VecDeque};

const CLOCK_PATH: &str = "/fapi/v1/time";
/// The stream may still be about to say it, and a new order takes a moment to be listed.
const GRACE_MS: f64 = 2_000.0;
/// Between look-ups of one order.
const RETRY: Backoff = Backoff::new(2_000.0, 16, 30_000.0);
/// Answers about an order that settle nothing before it is reported as not known.
const MAX_ANSWERS: u32 = 5;
/// The same for a look-up that keeps failing.
const MAX_WAIT_MS: f64 = 15.0 * 60_000.0;
/// How long nothing is asked after Bitrue limits this client.
const PAUSE: Backoff = Backoff::new(5_000.0, 16, 60_000.0);
/// Bitrue's maximum. A page this full may be cut off.
pub(crate) const TRADES_PAGE: usize = 1_000;
const MAX_PAGES: u32 = 10;
/// Clocks differ, and a silent stream is noticed after 20 s.
const MARGIN_MS: f64 = 60_000.0;
/// Without a stream, each 2 s account poll reads up to this many markets with an order or a
/// position, and one of all the others. With nothing open and no margin locked by an order
/// elsewhere, it is one market every fifth poll.
const GAP_READS: usize = 2;
const QUIET_POLLS: usize = 5;
/// How long the stream may take to open, or open again, before the account reads alone say which
/// markets' trades are searched.
const PATIENCE_MS: f64 = 30_000.0;
/// Until Bitrue's clock is asked for again while this computer's stands in for it.
const CLOCK_AGAIN_MS: f64 = 60_000.0;
const ROUNDING: ExecutionRounding = ExecutionRounding::Significant15;

#[derive(Default)]
pub(crate) struct Settling {
    /// The account stream is up.
    live: bool,
    started: f64,
    clock: Clock,
    /// Orders not known to have ended, or still owed a look-up.
    tracked: HashMap<String, Tracked>,
    /// Orders this client saw resting or placed, against the ones a stop became.
    resting: HashSet<String>,
    /// Look-ups that are due, on the order reads' lane.
    queue: VecDeque<String>,
    pub(crate) active: bool,
    /// The lane's last request was a look-up, so an order read goes next.
    yielded: bool,
    timer: Option<TimerId>,
    walk: Option<Walk>,
    sweeps: Vec<Sweep>,
    /// The stream opened: trades since then are read once the positions are.
    sweep_since: Option<f64>,
    down_at: Option<f64>,
    /// Position sizes at the last account read, and when it was.
    sizes: HashMap<String, f64>,
    sizes_at: Option<f64>,
    /// Markets whose position changed without a stream, and since when their trades are unread.
    moved: HashMap<String, f64>,
    /// Markets whose open orders were not read since the stream last opened.
    gap: HashSet<String>,
    polls: usize,
    others: usize,
    limits: u32,
    paused_until: f64,
    /// Margin is locked, so an order is open somewhere, perhaps one not seen yet.
    pub(crate) locked: bool,
}
/// Bitrue's clock, by which its trades and orders are dated, against this computer's.
#[derive(Default)]
struct Clock {
    /// What to add to this computer's time. None until it was read.
    offset: Option<f64>,
    /// It could not be read, so `offset` is this computer's own clock for now.
    own: bool,
    reading: bool,
    failures: u32,
    limits: u32,
    due: f64,
}
/// What an order filled before this session, which is never announced.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Old {
    Filled(f64),
    /// Its trades before this time on Bitrue's clock, and always those before the session.
    Before(f64),
}
impl Old {
    /// Its trades before this session.
    pub(crate) const SESSION: Self = Self::Before(0.0);
}
struct Tracked {
    symbol: String,
    conditional: bool,
    side: Option<OrderSide>,
    created: Option<f64>,
    old: Old,
    /// When it was last known to be open.
    seen_at: f64,
    /// The listed filled quantity already looked at.
    checked: f64,
    /// Look-ups in a row that found it open while the list left it out.
    open_answers: u32,
    owed: Option<Owed>,
}
struct Owed {
    step: Step,
    since: f64,
    answers: u32,
    failures: u32,
    due: f64,
}
#[derive(Clone, Debug)]
enum Step {
    /// How it ended.
    Order,
    /// The trades behind its fills.
    Trades(Fills),
    /// A stop or take profit that fired: the order it became, of this size.
    Triggered { size: f64 },
}
/// Quantities in coins.
#[derive(Clone, Debug, Default)]
pub(crate) struct Fills {
    /// None while the order is still open.
    pub(crate) ended: Option<OrderStatus>,
    pub(crate) filled: f64,
    /// Parts the stream itself proved, `(from, to, average)`: announced at that average, or
    /// without a price, if their trades are not found.
    pub(crate) proven: Vec<(f64, f64, Option<f64>)>,
}
/// An order as a list, the stream or a placement shows it.
#[derive(Clone, Default)]
pub(crate) struct Seen {
    pub(crate) id: String,
    pub(crate) filled: f64,
    pub(crate) conditional: bool,
    pub(crate) side: Option<OrderSide>,
    pub(crate) created: Option<f64>,
}
/// An order's own row.
pub(crate) struct Detail {
    pub(crate) status: OrderStatus,
    /// For a stop or take profit its size, as in the open-order list.
    pub(crate) executed: f64,
    pub(crate) side: Option<OrderSide>,
    pub(crate) created: Option<f64>,
}
/// Why a read has no answer.
pub(crate) enum Refusal {
    /// Bitrue says the order does not exist.
    NoOrder,
    Limited {
        retry_after: Option<f64>,
    },
    Other,
}
/// One market's trades, read window by window until no page is full.
struct Walk {
    symbol: String,
    start: Option<f64>,
    windows: Vec<Window>,
    orders: Vec<String>,
    sweep: Option<Sweep>,
    trades: HashMap<String, Vec<OrderTrade>>,
    seen: HashSet<String>,
    unreadable: HashSet<String>,
    pages: u32,
    cut: bool,
}
type Window = (Option<f64>, Option<f64>);
/// A market whose trades are searched for orders this client never saw.
#[derive(Clone)]
struct Sweep {
    symbol: String,
    /// On this computer's clock, and 0 for the start of the session.
    since: f64,
    asked: f64,
    answers: u32,
    failures: u32,
    due: f64,
}
/// A page of a market's trades, by order.
#[derive(Default)]
pub struct Page {
    pub(crate) rows: usize,
    pub(crate) times: Option<(f64, f64)>,
    pub(crate) trades: Vec<(String, OrderTrade)>,
    /// Orders with a row that proves no quantity; an empty ID for a row of no known order.
    pub(crate) unreadable: Vec<String>,
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-9 * a.abs().max(b.abs())
}
fn total(trades: &[OrderTrade], scale: f64) -> f64 {
    let contracts = trades.iter().map(|trade| trade.contracts).sum();
    scaled_quantity(contracts, scale, ROUNDING).unwrap_or(0.0)
}

impl Settling {
    pub(crate) fn tracks(&self, id: &str) -> bool {
        self.tracked.contains_key(id)
    }
    /// This computer's time on Bitrue's clock.
    fn dated(&self, time: f64) -> f64 {
        time + self.clock.offset.unwrap_or(0.0)
    }
    /// The same for a time from which trades are new, never before the session.
    fn new_since(&self, time: f64) -> f64 {
        self.dated(time.max(self.started))
    }
    pub(crate) fn stream_down(&mut self, now: f64) {
        if std::mem::take(&mut self.live) {
            self.down_at.get_or_insert(now);
        }
    }
    pub(crate) fn waiting(&self) -> bool {
        !self.queue.is_empty() || self.walk.is_some()
    }
    pub(crate) fn paused(&self, now: f64) -> Option<f64> {
        (self.paused_until > now).then_some(self.paused_until - now)
    }
    /// The next look-up that can go out: trades only once Bitrue's clock is known.
    fn next_queued(&mut self, clock: bool) -> Option<String> {
        let trades = |id: &String| {
            let owed = self.tracked.get(id).and_then(|order| order.owed.as_ref());
            owed.is_some_and(|owed| !matches!(owed.step, Step::Order))
        };
        let at = self.queue.iter().position(|id| clock || !trades(id))?;
        self.queue.remove(at)
    }
    /// When Bitrue's clock may be asked for next.
    fn clock_due(&self) -> f64 {
        self.clock.due.max(self.paused_until)
    }
    pub(crate) fn answered(&mut self) {
        self.limits = 0;
    }
    fn owed(&mut self, id: &str) -> Option<&mut Owed> {
        self.tracked.get_mut(id)?.owed.as_mut()
    }
}

impl Fills {
    fn add(&mut self, mut other: Self) {
        self.ended = other.ended.or(self.ended);
        self.filled = self.filled.max(other.filled);
        self.proven.append(&mut other.proven);
    }
}

impl Bitrue {
    /// The stream opened: what it missed is read from every market's next order list, and from
    /// the trades of markets with an order or a position.
    pub(crate) fn stream_live(&mut self, symbols: &[String]) {
        let settling = &mut self.account.settling;
        settling.live = true;
        settling.gap = symbols.iter().cloned().collect();
        let since = settling.down_at.take().map(|at| at - MARGIN_MS / 2.0);
        let since = since.unwrap_or(settling.started);
        settling.sweep_since = Some(settling.sweep_since.map_or(since, |old| old.min(since)));
    }
    /// Fresh positions show which markets may hold trades of orders never seen: after the stream
    /// opened every market with an order or a position, and without one those whose position moved.
    pub(crate) fn sweep_markets(&mut self, cx: &mut Cx<'_, Pending>) {
        self.note_moved(cx);
        let settling = &mut self.account.settling;
        let opened = settling.sweep_since.take();
        let blind = settling.down_at.unwrap_or(settling.started);
        let mut markets = HashMap::new();
        let never = !cx.private_feed_policy().streaming();
        if settling.live || never || cx.now - blind >= PATIENCE_MS {
            markets = std::mem::take(&mut settling.moved);
        }
        if let Some(since) = opened {
            for symbol in self.watched_symbols(cx) {
                let from = markets.entry(symbol).or_insert(since);
                *from = from.min(since);
            }
        }
        if markets.is_empty() {
            return;
        }
        let mut markets: Vec<_> = markets.into_iter().collect();
        markets.sort_by(|a, b| a.0.cmp(&b.0));
        let due = cx.now + GRACE_MS;
        for (symbol, since) in markets {
            let sweeps = &mut self.account.settling.sweeps;
            match sweeps.iter_mut().find(|sweep| sweep.symbol == symbol) {
                Some(sweep) => sweep.since = sweep.since.min(since),
                None => sweeps.push(Sweep {
                    symbol,
                    since,
                    asked: cx.now,
                    answers: 0,
                    failures: 0,
                    due,
                }),
            }
        }
        self.arm_settling(cx);
    }
    fn note_moved(&mut self, cx: &Cx<'_, Pending>) {
        let settling = &mut self.account.settling;
        let mut sizes = HashMap::new();
        for position in cx.store.positions() {
            let size = match position.side {
                PositionSide::Long => position.contracts,
                PositionSide::Short => -position.contracts,
            };
            *sizes.entry(position.symbol.clone()).or_insert(0.0) += size;
        }
        if !settling.live {
            // The first read of a session shows what may have filled since it began.
            let read = settling.sizes_at.map_or(0.0, |at| at - MARGIN_MS / 2.0);
            for symbol in sizes.keys().chain(settling.sizes.keys()) {
                let size = |sizes: &HashMap<_, f64>| sizes.get(symbol).copied().unwrap_or(0.0);
                if size(&sizes) != size(&settling.sizes) {
                    settling.moved.entry(symbol.clone()).or_insert(read);
                }
            }
        }
        settling.sizes = sizes;
        settling.sizes_at = Some(cx.now);
    }
    pub(crate) fn start_settling(&mut self, cx: &mut Cx<'_, Pending>) {
        self.account.settling.started = cx.now;
        self.read_clock(cx);
    }
    /// Which trades are new is told by Bitrue's clock, so none is judged before it was read. If it
    /// stays unreadable this computer's has to do, until a later read corrects it.
    fn read_clock(&mut self, cx: &mut Cx<'_, Pending>) {
        let settling = &mut self.account.settling;
        let wanted = settling.clock.offset.is_none() || settling.clock.own;
        if wanted && !settling.clock.reading && settling.clock_due() <= cx.now {
            settling.clock.reading = true;
            let request = Job::Account(Request::Clock { sent: cx.now });
            self.send(cx, Method::Get, CLOCK_PATH, None, None, request);
        }
    }
    pub(crate) fn clock_answered(&mut self, cx: &mut Cx<'_, Pending>, sent: f64, time: f64) {
        self.account.settling.clock = Clock {
            // It was read about halfway through the round trip.
            offset: Some(time - (sent + cx.now) / 2.0),
            ..Clock::default()
        };
        self.arm_settling(cx);
        self.start_order_lane(cx);
    }
    /// A limit says nothing about the clock: only other failures lead to this computer's.
    pub(crate) fn clock_failed(&mut self, cx: &mut Cx<'_, Pending>, limited: bool) {
        let clock = &mut self.account.settling.clock;
        clock.reading = false;
        if limited {
            clock.due = cx.now + PAUSE.delay(clock.limits);
            clock.limits = clock.limits.saturating_add(1);
        } else {
            clock.due = cx.now + RETRY.delay(clock.failures);
            clock.failures = clock.failures.saturating_add(1);
            if clock.failures >= MAX_ANSWERS {
                clock.offset = Some(0.0);
                clock.own = true;
                clock.due = cx.now + CLOCK_AGAIN_MS;
            }
        }
        self.arm_settling(cx);
        self.start_order_lane(cx);
    }
    pub(crate) fn track_order(&mut self, now: f64, symbol: &str, seen: &Seen, old: Old) {
        if self.account.ended(&seen.id) {
            return;
        }
        let now = self.account.settling.dated(now);
        let order = (self.account.settling.tracked)
            .entry(seen.id.clone())
            .or_insert_with(|| Tracked {
                symbol: symbol.to_owned(),
                conditional: seen.conditional,
                side: seen.side,
                created: seen.created,
                old,
                seen_at: now,
                checked: 0.0,
                open_answers: 0,
                owed: None,
            });
        order.side = order.side.or(seen.side);
        order.created = order.created.or(seen.created);
    }
    /// An order this client placed: all it fills is new, whenever a list first shows it.
    /// Bitrue answers a stop with an ID it does not list it under, so its list row starts it.
    pub(crate) fn placed(&mut self, now: f64, symbol: &str, mut order: Seen) {
        if order.conditional {
            return;
        }
        order.created = Some(self.account.settling.dated(now));
        self.track_order(now, symbol, &order, Old::Filled(0.0));
        self.account.placed(&order.id);
        self.account.settling.resting.insert(order.id);
    }
    fn owe(&mut self, cx: &mut Cx<'_, Pending>, id: &str, step: Step) {
        let now = cx.now;
        let Some(order) = self.account.settling.tracked.get_mut(id) else {
            return;
        };
        match &mut order.owed {
            Some(owed) => match (&mut owed.step, step) {
                (Step::Trades(known), Step::Trades(new)) => known.add(new),
                (Step::Order, Step::Trades(new)) if new.ended.is_some() => {
                    owed.step = Step::Trades(new)
                }
                // Its trades come first; the next list asks again how it ended.
                _ => return,
            },
            None => {
                // An order the list keeps leaving out is asked about ever less often.
                let wait = match (&step, order.open_answers) {
                    (Step::Order, answers @ 1..) => RETRY.delay(answers),
                    _ => GRACE_MS,
                };
                order.owed = Some(Owed {
                    step,
                    since: now,
                    answers: 0,
                    failures: 0,
                    due: now + wait,
                });
            }
        }
        self.arm_settling(cx);
    }
    pub(crate) fn owe_fills(&mut self, cx: &mut Cx<'_, Pending>, id: &str, fills: Fills) {
        self.owe(cx, id, Step::Trades(fills));
    }
    fn arm_settling(&mut self, cx: &mut Cx<'_, Pending>) {
        let settling = &mut self.account.settling;
        if let Some(timer) = settling.timer.take() {
            cx.clear_timer(timer);
        }
        let orders = settling
            .tracked
            .iter()
            .filter(|(id, _)| !settling.queue.contains(id))
            .filter_map(|(_, order)| order.owed.as_ref().map(|owed| owed.due));
        // One walk at a time: its end arms the next sweep.
        let idle = settling.walk.is_none();
        let sweeps = settling.sweeps.iter().filter(|_| idle);
        // Work that waits for Bitrue's clock asks for it again, and so does one that did without.
        let clock = &settling.clock;
        let wanted = clock.own || clock.offset.is_none() && settling.waiting();
        let clock = (wanted && !clock.reading).then(|| settling.clock_due());
        let due = orders
            .chain(sweeps.map(|sweep| sweep.due))
            .chain(clock)
            .min_by(f64::total_cmp);
        settling.timer = due
            .filter(|due| due.is_finite())
            .map(|due| cx.set_timer((due - cx.now).max(0.0)));
    }
    pub(crate) fn settle_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        let settling = &mut self.account.settling;
        if settling.timer != Some(timer) {
            return false;
        }
        settling.timer = None;
        let mut due: Vec<_> = settling
            .tracked
            .iter()
            .filter(|(id, _)| !settling.queue.contains(id))
            .filter_map(|(id, order)| Some((order.owed.as_ref()?.due, id.clone())))
            .filter(|(due, _)| *due <= cx.now)
            .collect();
        due.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        settling.queue.extend(due.into_iter().map(|(_, id)| id));
        // One market's trades answer for all its orders, so a sweep starts with nothing else out.
        let known = settling.clock.offset.is_some();
        if !known {
            for sweep in &mut settling.sweeps {
                sweep.due = sweep.due.max(cx.now + GRACE_MS);
            }
        }
        self.read_clock(cx);
        let settling = &mut self.account.settling;
        if known
            && settling.walk.is_none()
            && let Some(at) = settling.sweeps.iter().position(|sweep| sweep.due <= cx.now)
        {
            let sweep = settling.sweeps.swap_remove(at);
            let start = Some(settling.new_since(sweep.since));
            settling.walk = Some(Walk::new(sweep.symbol.clone(), start, Some(sweep)));
        }
        self.arm_settling(cx);
        self.start_order_lane(cx);
        true
    }
    /// Sends the next look-up, unless an order read waits and had to let the last one go first.
    pub(crate) fn next_settle(&mut self, cx: &mut Cx<'_, Pending>, reads_wait: bool) -> bool {
        if std::mem::take(&mut self.account.settling.yielded) && reads_wait {
            return false;
        }
        if self.next_page(cx) {
            return true;
        }
        // How an order ended is asked without Bitrue's clock, its trades only with it.
        let known = self.account.settling.clock.offset.is_some();
        while let Some(id) = self.account.settling.next_queued(known) {
            let Some(order) = self.account.settling.tracked.get_mut(&id) else {
                continue;
            };
            let Some(owed) = &mut order.owed else {
                continue;
            };
            if matches!(owed.step, Step::Order) {
                // Out until its answer sets the next due time.
                owed.due = f64::INFINITY;
                let path = format!(
                    "/fapi/v2/order?contractName={}&orderId={}&conditionOrder={}",
                    url::encode(&order.symbol),
                    url::encode(&id),
                    order.conditional
                );
                self.ask(cx, &path, None, Request::Settle { id });
                return true;
            }
            let symbol = order.symbol.clone();
            self.start_walk(cx.now, symbol);
            return self.next_page(cx);
        }
        if !known && self.account.settling.waiting() {
            self.read_clock(cx);
            self.arm_settling(cx);
        }
        false
    }
    fn ask(&mut self, cx: &mut Cx<'_, Pending>, path: &str, at: Option<ArrayAt>, request: Request) {
        self.account.settling.active = true;
        self.account.settling.yielded = true;
        self.send(cx, Method::Get, path, None, at, Job::Account(request));
    }
    /// One walk through a market's trades answers for every order of it that is due.
    fn start_walk(&mut self, now: f64, symbol: String) {
        let settling = &mut self.account.settling;
        let mut walk = Walk::new(symbol, None, None);
        let mut starts = Vec::new();
        for (id, order) in &mut settling.tracked {
            let Some(owed) = &mut order.owed else {
                continue;
            };
            if order.symbol != walk.symbol || matches!(owed.step, Step::Order) || owed.due > now {
                continue;
            }
            owed.due = f64::INFINITY;
            walk.orders.push(id.clone());
            starts.push(match owed.step {
                Step::Triggered { .. } => Some(order.seen_at),
                _ => order.created,
            });
        }
        walk.orders.sort();
        // An order of unknown age has them all read.
        walk.start = starts
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .and_then(|starts| starts.into_iter().min_by(f64::total_cmp))
            .map(|start| (start - MARGIN_MS).max(0.0));
        walk.windows = vec![(walk.start, None)];
        settling
            .queue
            .retain(|id| !walk.orders.iter().any(|order| order == id));
        settling.walk = Some(walk);
    }
    fn next_page(&mut self, cx: &mut Cx<'_, Pending>) -> bool {
        let Some(walk) = &self.account.settling.walk else {
            return false;
        };
        let &(from, to) = walk.windows.last().expect("an unread window");
        let mut path = format!(
            "/fapi/v2/myTrades?contractName={}&limit={TRADES_PAGE}",
            url::encode(&walk.symbol)
        );
        for (name, time) in [("startTime", from), ("endTime", to)] {
            if let Some(time) = time {
                path.push_str(&format!("&{name}={}", num::format(time.floor())));
            }
        }
        let request = Request::SettleTrades {
            symbol: walk.symbol.clone(),
            page: Page::default(),
        };
        let at = Some(ArrayAt::EnvelopeField("data"));
        self.ask(cx, &path, at, request);
        true
    }

    /// A market's complete open-order list. `after_open`: it was asked for on this stream.
    pub(crate) fn settle_listed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: &str,
        rows: &[Seen],
        after_open: bool,
    ) {
        let settling = &mut self.account.settling;
        let missed = !settling.live || settling.gap.contains(symbol);
        let started = settling.dated(settling.started);
        let clock = settling.clock.offset.is_some();
        if after_open {
            settling.gap.remove(symbol);
        }
        for row in rows {
            // What an older order filled is new only from the start of this session.
            let old = match row.created {
                Some(created) if clock && created >= started => Old::Filled(0.0),
                _ if row.filled == 0.0 => Old::Filled(0.0),
                _ => Old::SESSION,
            };
            self.track_order(cx.now, symbol, row, old);
            self.account.settling.resting.insert(row.id.clone());
            self.still_open(cx.now, &row.id);
            let Some(order) = self.account.settling.tracked.get_mut(&row.id) else {
                continue;
            };
            order.open_answers = 0;
            let looks = missed || matches!(order.old, Old::Before(_)) || order.owed.is_some();
            if looks && row.filled > order.checked && self.missing(&row.id, row.filled) {
                let filled = row.filled;
                self.owe_fills(
                    cx,
                    &row.id,
                    Fills {
                        filled,
                        ..Fills::default()
                    },
                );
            }
        }
        let mut gone: Vec<_> = (self.account.settling.tracked.iter())
            .filter(|(id, order)| order.symbol == symbol && !rows.iter().any(|row| row.id == **id))
            .map(|(id, _)| id.clone())
            .collect();
        gone.sort();
        for id in gone {
            self.owe(cx, &id, Step::Order);
        }
    }
    /// A list or the stream shows the order open: how it ended is no longer asked.
    pub(crate) fn still_open(&mut self, now: f64, id: &str) {
        let now = self.account.settling.dated(now);
        if let Some(order) = self.account.settling.tracked.get_mut(id) {
            order.seen_at = now;
            if matches!(&order.owed, Some(owed) if matches!(owed.step, Step::Order)) {
                order.owed = None;
            }
        }
    }
    /// Some of what the order filled was not announced, as far as this client can tell.
    fn missing(&self, id: &str, filled: f64) -> bool {
        match self.account.settling.tracked.get(id).map(|order| order.old) {
            Some(Old::Filled(old)) => self.account.undelivered(id, old, filled) > 0.0,
            Some(Old::Before(_)) => filled > 0.0,
            None => false,
        }
    }
    /// The stream or a list showed the order's end, with all it filled.
    pub(crate) fn order_ended(&mut self, cx: &mut Cx<'_, Pending>, id: &str, end: Fills) {
        let Some(order) = self.account.settling.tracked.get(id) else {
            return;
        };
        let untriggered = order.conditional && end.ended == Some(OrderStatus::Canceled);
        if !untriggered && self.missing(id, end.filled) {
            self.owe_fills(cx, id, end);
        } else {
            self.account.settling.tracked.remove(id);
        }
    }
    /// This client's cancel was accepted, which does not say what filled first. The stream's
    /// event does, or else a look-up: at once without a stream, or when a list shows it gone.
    /// A stop that could still be cancelled never fired.
    pub(crate) fn own_cancel_ended(&mut self, cx: &mut Cx<'_, Pending>, id: &str) {
        self.remember_terminal(id);
        let settling = &mut self.account.settling;
        if settling
            .tracked
            .get(id)
            .is_some_and(|order| order.conditional)
        {
            settling.tracked.remove(id);
        } else if !settling.live {
            self.owe(cx, id, Step::Order);
        }
    }

    fn settle_done(&mut self, cx: &mut Cx<'_, Pending>) {
        self.account.settling.active = false;
        self.arm_settling(cx);
        self.pace_order_lane(cx, 200.0);
    }
    /// Bitrue limits this client: nothing on the lane is asked for a while.
    pub(crate) fn pause_reads(&mut self, cx: &mut Cx<'_, Pending>, retry_after: Option<f64>) {
        let settling = &mut self.account.settling;
        let wait = PAUSE.delay(settling.limits).max(retry_after.unwrap_or(0.0));
        settling.limits = settling.limits.saturating_add(1);
        settling.paused_until = settling.paused_until.max(cx.now + wait);
    }
    pub(crate) fn settle_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: Option<&str>,
        refusal: &Refusal,
    ) {
        if let (Some(id), Refusal::NoOrder) = (id, refusal) {
            // The list has the last word: it may show the order again.
            let symbol = self.account.settling.tracked.get(id);
            let symbol = symbol.map(|order| order.symbol.clone());
            self.unsettled(cx, id, None);
            self.settle_done(cx);
            if let Some(symbol) = symbol {
                self.refresh_orders(cx, vec![symbol]);
            }
            return;
        }
        let limited = matches!(refusal, Refusal::Limited { .. });
        if let Some(id) = id {
            self.wait_out(cx, id);
        } else if !limited && let Some(walk) = self.account.settling.walk.take() {
            // A limited page is asked for again after the pause; the pages before it stay.
            for id in &walk.orders {
                self.wait_out(cx, id);
            }
            if let Some(mut sweep) = walk.sweep {
                sweep.due = cx.now + RETRY.delay(sweep.failures);
                sweep.failures = sweep.failures.saturating_add(1);
                self.keep_sweep(cx, sweep);
            }
        } else {
            let since = |settling: &Settling, id: &String| {
                let owed = settling.tracked.get(id)?.owed.as_ref()?;
                Some(cx.now - owed.since)
            };
            let settling = &self.account.settling;
            let expired = settling.walk.as_ref().is_some_and(|walk| {
                let orders = walk.orders.iter().filter_map(|id| since(settling, id));
                let sweep = walk.sweep.iter().map(|sweep| cx.now - sweep.asked);
                orders.chain(sweep).any(|waited| waited >= MAX_WAIT_MS)
            });
            if expired {
                return self.settle_failed(cx, None, &Refusal::Other);
            }
        }
        self.settle_done(cx);
    }
    /// A failure says nothing about the order, but it is not waited out for ever.
    fn wait_out(&mut self, cx: &mut Cx<'_, Pending>, id: &str) {
        let Some(owed) = self.account.settling.owed(id) else {
            return;
        };
        if cx.now - owed.since >= MAX_WAIT_MS {
            return self.give_up(cx, id, None);
        }
        owed.due = cx.now + RETRY.delay(owed.failures);
        owed.failures = owed.failures.saturating_add(1);
    }
    fn keep_sweep(&mut self, cx: &mut Cx<'_, Pending>, sweep: Sweep) {
        if sweep.answers < MAX_ANSWERS && cx.now - sweep.asked < MAX_WAIT_MS {
            return self.account.settling.sweeps.push(sweep);
        }
        let symbol = sweep.symbol;
        let message = format!(
            "Your {symbol} fills from the time without account updates could not be read. Check your fills on Bitrue."
        );
        let fields = vec![("symbol", symbol.into())];
        // The code hosts show to the user.
        cx.event(Level::Warn, code::ORDER_PARTIALLY_FILLED, message, fields);
    }
    /// An answer that proves nothing yet, with the order's trades if the list of them is complete.
    fn unsettled(&mut self, cx: &mut Cx<'_, Pending>, id: &str, trades: Option<&[OrderTrade]>) {
        let Some(owed) = self.account.settling.owed(id) else {
            return;
        };
        owed.answers += 1;
        if owed.answers < MAX_ANSWERS && cx.now - owed.since < MAX_WAIT_MS {
            owed.due = cx.now + RETRY.delay(owed.answers - 1);
        } else {
            self.give_up(cx, id, trades);
        }
    }
    /// The last word on an order nothing accounts for. What is proven is still announced: its
    /// real trades, then what the stream itself showed, at the average or without a price.
    fn give_up(&mut self, cx: &mut Cx<'_, Pending>, id: &str, trades: Option<&[OrderTrade]>) {
        let Some(owed) = self.account.settling.owed(id) else {
            return;
        };
        let step = owed.step.clone();
        let trades_known = matches!(step, Step::Trades(_));
        let what = match step {
            Step::Trades(fills) => {
                // Some trades without the rest have no known place among fills announced before,
                // so they could repeat one.
                let untouched = !self.account.delivered_any(id, fills.filled);
                if let Some(trades) = trades.filter(|_| untouched) {
                    self.announce(cx, id, trades);
                }
                self.announce_proven(cx, id, &fills);
                let order = self.account.settling.tracked.get_mut(id).expect("owed");
                order.owed = None;
                order.checked = fills.filled;
                let before = matches!(order.old, Old::Before(_));
                if before {
                    order.old = Old::Filled(fills.filled);
                }
                let missing = self.missing(id, fills.filled);
                if let Some(status) = fills.ended {
                    self.conclude(cx, id, status, 0.0);
                } else if before || !missing {
                    // It was part filled when this session began, and nothing shows more.
                    return;
                }
                if !missing && !before {
                    return;
                }
                match fills.ended {
                    Some(_) => {
                        "has ended and at least part of it filled, but the amount or price is not known"
                    }
                    None => {
                        "filled further while account updates were missing, but the amount or price is not known"
                    }
                }
            }
            Step::Order => "is no longer open, and whether it filled is not known",
            Step::Triggered { .. } => "was triggered, and what it filled is not known",
        };
        let known = self.account.settling.tracked.get(id);
        let symbol = known.map(|order| order.symbol.clone());
        if !trades_known {
            self.account.settling.tracked.remove(id);
        }
        let symbol = symbol.or_else(|| {
            let row = cx.store.order(id).or_else(|| cx.store.lost_order(id));
            row.map(|row| row.symbol.clone())
        });
        let symbol = symbol.unwrap_or_else(|| "Bitrue".to_owned());
        cx.event(
            Level::Warn,
            code::ORDER_PARTIALLY_FILLED,
            format!("Your {symbol} order {id} {what}. Check your fills on Bitrue."),
            vec![("orderId", id.to_owned().into()), ("symbol", symbol.into())],
        );
    }
    fn announce_proven(&mut self, cx: &mut Cx<'_, Pending>, id: &str, fills: &Fills) {
        let order = &self.account.settling.tracked[id];
        let (symbol, side) = (order.symbol.clone(), order.side);
        for &(from, to, average) in &fills.proven {
            if let (Some(side), Ok(interval)) = (side, QuantityInterval::new(from, to)) {
                let proof = PricedInterval::announced(interval, average, ROUNDING);
                self.deliver(cx, id, &symbol, side, None, proof);
            }
        }
    }
    fn deliver(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        symbol: &str,
        side: OrderSide,
        trade: Option<&str>,
        proof: PricedInterval,
    ) {
        if let Ok(Some(delivery)) = self.account.execution(id, proof) {
            cx.fill(Fill {
                id: trade.map(str::to_owned),
                order_id: id.to_owned(),
                symbol: symbol.to_owned(),
                side,
                price: delivery.price(),
                amount: delivery.amount(),
            });
        }
    }

    /// The order's own row, none when it could not be read.
    pub(crate) fn settle_order(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        detail: Option<Detail>,
    ) {
        self.look_at(cx, id, detail);
        self.settle_done(cx);
    }
    fn look_at(&mut self, cx: &mut Cx<'_, Pending>, id: &str, detail: Option<Detail>) {
        let now = cx.now;
        let seen_at = self.account.settling.dated(now);
        // The stream may have ended it, or shown it open, while this read was out.
        let Some(order) = self.account.settling.tracked.get_mut(id) else {
            return;
        };
        let Some(owed) = &mut order.owed else {
            return;
        };
        if !matches!(owed.step, Step::Order) {
            owed.due = now;
            return;
        }
        let Some(detail) = detail else {
            return self.unsettled(cx, id, None);
        };
        order.side = order.side.or(detail.side);
        order.created = detail.created.or(order.created);
        let filled = detail.executed;
        match detail.status {
            OrderStatus::Canceled if order.conditional || filled == 0.0 => {
                self.conclude(cx, id, OrderStatus::Canceled, 0.0)
            }
            OrderStatus::Closed if filled == 0.0 => self.unsettled(cx, id, None),
            OrderStatus::Closed if order.conditional => {
                owed.step = Step::Triggered { size: filled };
                owed.due = now;
            }
            OrderStatus::Canceled | OrderStatus::Closed => {
                owed.step = Step::Trades(Fills {
                    ended: Some(detail.status),
                    filled,
                    ..Fills::default()
                });
                owed.due = now;
            }
            // Open, whatever the list left out. The next list or event goes on from here.
            _ => {
                order.owed = None;
                order.seen_at = seen_at;
                order.open_answers = order.open_answers.saturating_add(1);
                let conditional = order.conditional;
                if !conditional && filled > order.checked && self.missing(id, filled) {
                    let fills = Fills {
                        filled,
                        ..Fills::default()
                    };
                    self.owe_fills(cx, id, fills);
                }
                if let Some(row) = cx.store.lost_order(id).cloned() {
                    cx.store.upsert_order(row);
                }
            }
        }
    }
    /// A page of the market's trades. The walk ends when no window is left to read.
    pub(crate) fn settle_page(&mut self, cx: &mut Cx<'_, Pending>, page: Page) {
        let Some(mut walk) = self.account.settling.walk.take() else {
            return self.settle_done(cx);
        };
        walk.take(page);
        if walk.windows.is_empty() {
            for id in std::mem::take(&mut walk.orders) {
                self.settle_trades(cx, &id, &walk);
            }
            if let Some(sweep) = walk.sweep.take() {
                self.settle_sweep(cx, sweep, &walk);
            }
        } else {
            self.account.settling.walk = Some(walk);
        }
        self.settle_done(cx);
    }
    fn scale(cx: &Cx<'_, Pending>, symbol: &str) -> f64 {
        let market = cx.store.market(symbol);
        market.map_or(0.0, |m| m.contract_size.unwrap_or(m.precision.amount))
    }
    fn settle_trades(&mut self, cx: &mut Cx<'_, Pending>, id: &str, walk: &Walk) {
        let now = cx.now;
        let Some(owed) = self.account.settling.owed(id) else {
            return;
        };
        let scale = Self::scale(cx, &walk.symbol);
        let complete = !walk.cut;
        let trades = walk.trades(id).filter(|_| complete);
        match owed.step.clone() {
            // It left the list meanwhile: its end is looked up first.
            Step::Order => owed.due = now,
            Step::Trades(fills) => {
                let found = trades.map_or(0.0, |trades| total(trades, scale));
                let whole = close(found, fills.filled)
                    // An open order goes on filling after the list that was compared.
                    || fills.ended.is_none() && found > fills.filled;
                match trades.filter(|_| whole) {
                    Some(trades) => {
                        self.announce(cx, id, trades);
                        self.settled(cx, id, fills.ended, found);
                    }
                    None => self.unsettled(cx, id, trades),
                }
            }
            Step::Triggered { size } => {
                if complete && self.settle_triggered(cx, id, size, scale, walk) {
                    self.conclude(cx, id, OrderStatus::Closed, size);
                } else {
                    self.unsettled(cx, id, None);
                }
            }
        }
    }
    fn settled(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        ended: Option<OrderStatus>,
        found: f64,
    ) {
        self.account.delivered_to(id, found);
        match ended {
            Some(status) => self.conclude(cx, id, status, found),
            None => {
                let order = self.account.settling.tracked.get_mut(id).expect("tracked");
                order.owed = None;
                order.checked = found;
            }
        }
    }
    /// Announces what the ledger does not have of an order's trades, all of them from its start.
    fn announce(&mut self, cx: &mut Cx<'_, Pending>, id: &str, trades: &[OrderTrade]) {
        let settling = &mut self.account.settling;
        let session = settling.new_since(0.0);
        let Some(order) = settling.tracked.get_mut(id) else {
            return;
        };
        let symbol = order.symbol.clone();
        let scale = Self::scale(cx, &symbol);
        // The stream's own arithmetic, so its interval ends and these are the same numbers.
        let coins = |contracts: f64| scaled_quantity(contracts, scale, ROUNDING).unwrap_or(0.0);
        let old = match order.old {
            Old::Filled(old) => old,
            Old::Before(time) => {
                let time = time.max(session);
                let old = trades.iter().filter(|trade| trade.time < time);
                let old = coins(old.map(|trade| trade.contracts).sum());
                order.old = Old::Filled(old);
                self.account.reopen(id, old);
                old
            }
        };
        let mut contracts = 0.0;
        for trade in trades {
            let from = coins(contracts).max(old);
            contracts += trade.contracts;
            let proof = QuantityInterval::new(from, coins(contracts))
                .and_then(|interval| PricedInterval::uniform(interval, trade.price, ROUNDING));
            if let Ok(proof) = proof {
                self.deliver(cx, id, &symbol, trade.side, Some(&trade.id), proof);
            }
        }
    }
    /// A stop's or take profit's fills are the trades of the order it became, which Bitrue may
    /// give another ID. Only one order of its side and size since it was last open proves that.
    fn settle_triggered(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        size: f64,
        scale: f64,
        walk: &Walk,
    ) -> bool {
        let order = &self.account.settling.tracked[id];
        let (symbol, side, since) = (order.symbol.clone(), order.side, order.seen_at);
        let fits = |id: &str| {
            let trades = walk.trades(id)?;
            let fired = trades.iter().all(|trade| {
                trade.time >= since - MARGIN_MS / 2.0 && side.is_none_or(|side| side == trade.side)
            });
            (fired && close(total(trades, scale), size)).then_some(trades)
        };
        let became = if fits(id).is_some() {
            Some(id.to_owned())
        } else {
            let resting = &self.account.settling.resting;
            let mut others = walk
                .trades
                .keys()
                .filter(|other| !resting.contains(*other) && fits(other).is_some());
            others.next().filter(|_| others.next().is_none()).cloned()
        };
        let Some((became, trades)) =
            became.and_then(|id| fits(&id).map(|trades| (id.clone(), trades)))
        else {
            return false;
        };
        let old = Old::Filled(0.0);
        let seen = Seen {
            id: became.clone(),
            side,
            ..Seen::default()
        };
        self.track_order(cx.now, &symbol, &seen, old);
        self.announce(cx, &became, trades);
        self.account.delivered_to(&became, size);
        if became != id {
            self.account.settling.tracked.remove(&became);
            self.account.remember_terminal(&became, OrderStatus::Closed);
        }
        true
    }
    /// Trades of orders this client never saw: each is looked up like any other.
    fn settle_sweep(&mut self, cx: &mut Cx<'_, Pending>, mut sweep: Sweep, walk: &Walk) {
        if walk.cut || walk.unreadable.contains("") {
            sweep.due = cx.now + RETRY.delay(sweep.answers);
            sweep.answers += 1;
            return self.keep_sweep(cx, sweep);
        }
        let since = self.account.settling.new_since(sweep.since);
        // Bitrue's clock was read meanwhile, and the session began before what was searched.
        if walk.start.is_some_and(|start| start > since) {
            sweep.due = cx.now;
            return self.account.settling.sweeps.push(sweep);
        }
        let mut found: Vec<_> = walk.trades.iter().collect();
        found.sort_by_key(|(id, _)| *id);
        for (id, trades) in found {
            let new = trades.iter().any(|trade| trade.time >= since);
            if new && !self.account.settling.tracks(id) && !self.account.knows(id) {
                let seen = Seen {
                    id: id.clone(),
                    side: trades.first().map(|trade| trade.side),
                    ..Seen::default()
                };
                self.track_order(cx.now, &sweep.symbol, &seen, Old::Before(since));
                self.owe(cx, id, Step::Order);
            }
        }
    }
    /// The order's end, on the row this client last had of it, as the stream would show it.
    fn conclude(&mut self, cx: &mut Cx<'_, Pending>, id: &str, status: OrderStatus, filled: f64) {
        self.account.settling.tracked.remove(id);
        self.account.remember_terminal(id, status);
        let row = cx.store.order(id).or_else(|| cx.store.lost_order(id));
        let Some(mut row) = row.cloned().filter(|row| !terminal(row.status)) else {
            return;
        };
        row.status = status;
        row.filled = row.filled.max(filled).min(row.amount.max(filled));
        row.remaining = (row.amount - row.filled).max(0.0);
        cx.store.upsert_order(row);
    }

    /// Without a stream, orders are read with the account poll instead.
    pub(crate) fn poll_orders_in_gap(&mut self, cx: &mut Cx<'_, Pending>) {
        let account = &self.account;
        if account.settling.live || account.reading_orders() {
            return;
        }
        let ready = |symbol: &String| account.order_ready(symbol);
        let watched = self.watched_symbols(cx);
        let polls = account.settling.polls;
        let nothing = watched.is_empty() && !account.settling.locked;
        let quiet = nothing && !polls.is_multiple_of(QUIET_POLLS);
        let mut next: Vec<String> = watched
            .iter()
            .cycle()
            .skip(polls % watched.len().max(1) * GAP_READS % watched.len().max(1))
            .take(GAP_READS.min(watched.len()))
            .filter(|symbol| ready(symbol))
            .cloned()
            .collect();
        let others: Vec<_> = (cx.store.markets().iter())
            .map(|market| &market.symbol)
            .filter(|symbol| !watched.contains(symbol))
            .collect();
        let turn = account.settling.others;
        if !quiet && !others.is_empty() {
            let other = others[turn % others.len()];
            next.extend(ready(other).then(|| other.clone()));
            self.account.settling.others = turn.wrapping_add(1);
        }
        self.account.settling.polls = polls.wrapping_add(1);
        if !next.is_empty() {
            self.refresh_orders(cx, next);
        }
    }
    /// Markets with an order that may still be open, or with a position.
    pub(crate) fn watched_symbols(&self, cx: &Cx<'_, Pending>) -> Vec<String> {
        let positions = cx.store.positions().iter();
        let held = positions.filter(|p| p.contracts != 0.0).map(|p| &p.symbol);
        let orders = self.account.settling.tracked.values().map(|o| &o.symbol);
        let mut symbols: Vec<_> = held.chain(orders).cloned().collect();
        symbols.sort();
        symbols.dedup();
        symbols
    }
}

impl Walk {
    fn new(symbol: String, start: Option<f64>, sweep: Option<Sweep>) -> Self {
        Self {
            symbol,
            start,
            windows: vec![(start, None)],
            orders: Vec::new(),
            sweep,
            trades: HashMap::new(),
            seen: HashSet::new(),
            unreadable: HashSet::new(),
            pages: 0,
            cut: false,
        }
    }
    /// An order's trades in the order they happened; none if a row of it proves no quantity.
    fn trades(&self, id: &str) -> Option<&[OrderTrade]> {
        let unreadable = self.unreadable.contains(id) || self.unreadable.contains("");
        self.trades
            .get(id)
            .filter(|_| !unreadable)
            .map(Vec::as_slice)
    }
    /// A full page may be cut off at either end, whichever way Bitrue orders it: what lies
    /// before and after it is read too.
    fn take(&mut self, page: Page) {
        let window = self.windows.pop().expect("the window asked for");
        self.pages += 1;
        for (order, trade) in page.trades {
            if self.seen.insert(trade.id.clone()) {
                self.trades.entry(order).or_default().push(trade);
            }
        }
        self.unreadable.extend(page.unreadable);
        if page.rows >= TRADES_PAGE {
            let (from, to) = window;
            let rest = page.times.map(|(first, last)| {
                [(from, Some(first)), (Some(last), to)]
                    .map(|part| (part != window && first < last).then_some(part))
            });
            match rest {
                Some([Some(before), Some(after)]) if self.pages < MAX_PAGES => {
                    self.windows.extend([after, before])
                }
                _ => {
                    self.cut = true;
                    self.windows.clear();
                }
            }
        }
        if self.windows.is_empty() {
            for trades in self.trades.values_mut() {
                trades.sort_by(|a, b| {
                    let by_id = (a.id.len(), &a.id).cmp(&(b.id.len(), &b.id));
                    a.time.total_cmp(&b.time).then(by_id)
                });
            }
        }
    }
}
