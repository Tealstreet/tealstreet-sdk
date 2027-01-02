//! Cancelling a partly filled entry whose attached stop works only once the entry has filled whole
//! and goes with it (TEAL-1267, TEAL-1292). The filled part first gets a separate stop at the same
//! price, and the entry is cancelled only once a list shows that stop. The same stop is placed
//! while the entry still rests (`Keep`) and before an edit that re-places it (`Edit`). This holds
//! every decision and word; a venue brings its own reads, writes and waits.
use crate::error::{
    CANCEL_HELD, ErrorCause, ErrorKind, Outcome, VenueError, already_filled, closed_unconfirmed,
};
use crate::log::Level;
use crate::model::{
    AttachedStopScope, Order, OrderSide, OrderStatus, OrderType, PlaceOrderOpts, PositionSide,
    StopTriggerType,
};
use crate::protective_amend::{FRESH_TICKER_MS, fresh_reference};
use crate::stop_move::names;
use crate::write_plan::{Element, ElementOutcome, ElementResult};
use crate::{Store, num};
use std::collections::{HashMap, HashSet, VecDeque};

/// Starts the text of an entry's own unconfirmed cancel, which also says what its filled part has.
pub const CANCEL_UNCONFIRMED: &str = "Cancelling your ";

/// How long one read of the venue's history answers for an entry's separate stops.
const HISTORY_MS: f64 = 60_000.0;
/// How long a stop that no read shows can still land: BloFin refuses a request signed longer ago
/// (152405), and Hyperliquid names no limit, so there both reads must miss it this far apart too.
const LAND_MS: f64 = 60_000.0;
/// How many entries [`Stops`] remembers.
const KNOWN_KEPT: usize = 1024;

/// What a venue's stops are like.
#[derive(Clone, Copy)]
pub struct Rules {
    pub venue: &'static str,
    /// The venue rejects a stop worth less when it fires, unless it closes the whole position: by the
    /// side of the entry it protects. 0 where any size works.
    pub least: fn(OrderSide) -> f64,
    /// A cancel still places one worth this: nothing more fills after it, and one that may be
    /// refused beats none.
    pub last_resort: f64,
    /// How many characters of a client ID are its namespace. The entry's mark follows them.
    pub keep: usize,
}
impl Rules {
    /// Whether a client ID is that of a separate stop for this entry.
    pub fn marks(&self, tag: Option<&str>, entry: &str) -> bool {
        tag.and_then(|tag| tag.get(self.keep..))
            .is_some_and(|rest| rest.starts_with(&mark(entry)))
    }
    /// Ties a venue's own separate stop to its entry, so `Cover` counts it and takes it back.
    pub fn tied(&self, id: String, entry: &str) -> String {
        self.tie(id, entry, 0)
    }
    /// Ties a new client ID to the entry, with the lots of the smaller stops it replaced: any
    /// client can then tell from the venue's own rows what the filled part was given.
    fn tie(&self, mut id: String, entry: &str, replaced: u32) -> String {
        let mut text = mark(entry);
        if self.last_resort > 0. {
            text.push_str(&format!("{replaced:08x}"));
        }
        let end = self.keep + text.len();
        if id.is_ascii() && end < id.len() {
            id.replace_range(self.keep..end, &text);
        }
        id
    }
    fn replaced(&self, tag: &str) -> u32 {
        let from = self.keep + 10;
        tag.get(from..from + 8)
            .filter(|_| self.last_resort > 0.)
            .and_then(|lots| u32::from_str_radix(lots, 16).ok())
            .unwrap_or_default()
    }
}
/// `f9` and the entry ID's FNV-1a hash.
pub(crate) fn mark(entry: &str) -> String {
    let hash = entry.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    format!("f9{hash:08x}")
}

/// Every separate stop known for each entry's filled part, resting or not. One that ended still
/// counts, so none is put back after the trader cancels it, and none is sent twice.
#[derive(Default)]
pub struct Stops(HashMap<String, Known>);
/// How a separate stop ended, from the venue's past stops.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum End {
    /// Taken back, by anyone, or it found nothing left to close.
    Cancelled,
    /// It fired. `closed`: how much it closed, where the venue says. It can close less than its size,
    /// for example when it met the rest of the trader's own order.
    Fired { closed: Option<f64> },
}
/// A stop in the venue's history; `end` is `None` while it is not over.
pub struct Past {
    pub tag: String,
    pub size: f64,
    pub end: Option<End>,
}
/// One read of the venue's stops, resting or past.
#[derive(Clone, Copy)]
pub struct Looked {
    /// When it was asked for.
    pub at: f64,
    /// It shows every stop since then.
    pub since: f64,
}
impl Looked {
    /// One that may be full (`capped`) reaches back only to its oldest row, dated by `times`. An
    /// undated row says nothing of how far.
    pub fn past(at: f64, capped: bool, times: impl Iterator<Item = f64>) -> Self {
        let since = match capped {
            true => times
                .map(|time| if time > 0. { time } else { f64::INFINITY })
                .reduce(
                    |oldest, time| match oldest.is_finite() && time.is_finite() {
                        true => oldest.min(time),
                        false => f64::INFINITY,
                    },
                )
                .unwrap_or(f64::INFINITY),
            false => f64::NEG_INFINITY,
        };
        Self { at, since }
    }
    /// A list of what rests, unless rows may be left out.
    pub fn list(at: f64, capped: bool) -> Option<Self> {
        (!capped).then_some(Self {
            at,
            since: f64::NEG_INFINITY,
        })
    }
}
/// A stop that was sent and that nothing has shown yet.
struct Unseen {
    sent: f64,
    /// When the first two reads that miss it were asked for.
    missed: Option<f64>,
    /// What the smaller stops it was to replace hold.
    retires: f64,
}
struct Trimmed {
    at: f64,
    /// The position then.
    held: f64,
    /// The client IDs of the stops that were to stay.
    stays: Vec<String>,
}
#[derive(Default)]
struct Known {
    /// Sizes by client ID.
    sizes: HashMap<String, f64>,
    /// Those that may never have landed. They count as given until that is proven.
    unseen: HashMap<String, Unseen>,
    /// How those that are over ended.
    ends: HashMap<String, End>,
    /// The most the entry was seen to have filled: a list can trail a fill that has its stop.
    filled: f64,
    /// The position and the entry's fills as last read.
    held: Option<(f64, f64)>,
    /// What fired stops left open and was given a stop again, which happens once.
    refired: f64,
    placed_again: bool,
    /// The most the trader was told is open after a stop fired.
    told_open: f64,
    /// What the smaller stops held that a larger one replaced.
    replaced: f64,
    /// The last time an extra stop was taken back here. Another client may have taken the other.
    trimmed: Option<Trimmed>,
    /// The entry's own attached stop.
    own: String,
    read_at: Option<f64>,
    told_small: bool,
}
impl Stops {
    fn of(&mut self, entry: &str) -> &mut Known {
        if self.0.len() >= KNOWN_KEPT && !self.0.contains_key(entry) {
            self.0.clear();
        }
        self.0.entry(entry.to_owned()).or_default()
    }
    /// Whether this client knows of a separate stop for the entry, whatever became of it.
    pub fn has_any(&self, entry: &str) -> bool {
        self.0
            .get(entry)
            .is_some_and(|known| !known.sizes.is_empty())
    }
    fn forget(&mut self, part: &Part) {
        if let Some(id) = &part.placed {
            let known = self.of(&part.entry.id);
            known.sizes.remove(id);
            known.unseen.remove(id);
            known.replaced -= part.retires;
        }
    }
}
impl Known {
    fn sent(&mut self, id: &str, size: f64, retires: f64, now: f64) {
        self.sizes.insert(id.to_owned(), size);
        let unseen = Unseen {
            sent: now,
            missed: None,
            retires,
        };
        self.unseen.insert(id.to_owned(), unseen);
    }
    /// The venue shows this stop, in whatever state.
    fn seen(&mut self, id: &str) {
        self.unseen.remove(id);
    }
    fn has_fired(&self) -> bool {
        (self.ends.values()).any(|end| matches!(end, End::Fired { .. }))
    }
    fn fired(&self) -> f64 {
        let is_fired = |tag: &String| matches!(self.ends.get(tag), Some(End::Fired { .. }));
        let sizes = self.sizes.iter().filter(|(tag, _)| is_fired(tag));
        sizes.map(|(_, size)| size).sum()
    }
    /// How much of what was given was for a part that had one already. That is certain once more was
    /// given than has filled. Stops double as a whole, so one that is over counts whole.
    fn twice(&self, filled: f64, step: f64) -> f64 {
        let over = self.sizes.values().sum::<f64>() - self.replaced - filled;
        if over < step * (1. - 1e-6) {
            return 0.;
        }
        let over = tidy(over);
        let twin = |tag: &String, size: f64| {
            let mut others = self.sizes.iter().filter(|(own, _)| *own != tag);
            others.any(|(_, other)| *other >= size * (1. - 1e-9))
        };
        (self.ends.iter())
            .filter(|(_, end)| **end == End::Cancelled)
            .filter_map(|(tag, _)| Some((tag, *self.sizes.get(tag)?)))
            .filter(|(tag, size)| *size >= over * (1. - 1e-9) && twin(tag, *size))
            .map(|(_, size)| size)
            .min_by(f64::total_cmp)
            .unwrap_or(over)
    }
    /// `list` and `past` show none of the unseen ones. A stop stops counting once both, asked for
    /// after it was sent, miss it twice, [`LAND_MS`] apart: one look can come before it lands.
    fn missing(&mut self, list: Option<Looked>, past: Option<Looked>) {
        let (Some(list), Some(past)) = (list, past) else {
            return;
        };
        let at = list.at.min(past.at);
        let mut never = Vec::new();
        for (id, unseen) in &mut self.unseen {
            // The venue's clock dates its rows, so a full answer must reach well before the send.
            if at <= unseen.sent || list.since.max(past.since) + LAND_MS > unseen.sent {
                continue;
            }
            if at - *unseen.missed.get_or_insert(at) >= LAND_MS {
                never.push((id.clone(), unseen.retires));
            }
        }
        for (id, retires) in never {
            self.sizes.remove(&id);
            self.unseen.remove(&id);
            self.replaced -= retires;
        }
    }
}

/// Why a filled part gets its stop.
#[derive(Clone, Copy, PartialEq)]
pub enum Purpose {
    /// Its entry is being cancelled.
    Cancel,
    /// Its entry is about to be re-placed with this stop price.
    Edit(f64),
    /// Its entry still rests, or has just ended.
    Keep,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Stage {
    /// Reading what each entry has filled.
    Judging,
    /// Between entries.
    Next,
    /// One large enough to work is listed, and the smaller ones it replaces are being cancelled.
    Retiring,
    /// The separate stops are being moved to the edited price.
    Moving,
    /// The separate stop is being placed, then looked for.
    Placing,
    /// The entry is being cancelled.
    Clearing,
    /// Its final fills are being read.
    Closing,
    /// A stop for what filled during the cancel is being placed.
    Topping,
    /// The entry filled whole, so the separate stop is being cancelled.
    Dropping,
}

/// A part-filled entry whose stop goes with it.
#[derive(Clone)]
pub struct Part {
    pub entry: Order,
    /// The attached stop: its ID, where the venue lists it before the fill, and its price.
    pub stop_id: String,
    pub stop: f64,
    /// Its client ID, whose namespace the separate stop keeps.
    pub tag: Option<String>,
    pub take_profit: bool,
    pub filled: f64,
    /// Sized stops at least as near on this side, by size and price.
    guards: Vec<(f64, f64)>,
    /// The separate stops it already has: ID, client ID, size and price.
    ours: Vec<(String, String, f64, f64)>,
    /// Smaller separate stops to cancel once the one that replaces them is listed, by ID.
    leaving: Vec<String>,
    /// All that such stops held, and the same in lots.
    replaced: (f64, u32),
    /// What those it replaces now hold.
    retires: f64,
    pub size: f64,
    /// The position it belongs to, as last read.
    held: f64,
    /// The separate stop's client ID, once it is sent.
    pub placed: Option<String>,
    /// Its entry is cancelled with no separate stop, which the part is too small for.
    bare: bool,
    /// The venue called it already gone when its cancel arrived (TEAL-1262).
    gone: bool,
    /// The separate stop that one for all of it is replacing: its client ID and size.
    smaller: Option<(String, f64)>,
    /// Its entry has ended, or a stop on the whole position covers it: only extra stops go.
    trims: bool,
    /// What the trader is told once the stops that leave are extra ones and are gone.
    extra: Option<String>,
}
impl Part {
    /// Whether a stop at this price protects at least as well.
    fn near(&self, price: f64) -> bool {
        match self.entry.side {
            OrderSide::Buy => price >= self.stop,
            OrderSide::Sell => price <= self.stop,
        }
    }
    fn new(entry: Order, filled: f64, stop: Attached) -> Self {
        Self {
            stop_id: stop.id,
            stop: stop.price,
            tag: stop.tag,
            take_profit: stop.take_profit,
            entry,
            filled,
            guards: Vec::new(),
            ours: Vec::new(),
            leaving: Vec::new(),
            replaced: (0., 0),
            retires: 0.,
            size: 0.,
            held: 0.,
            placed: None,
            bare: false,
            gone: false,
            smaller: None,
            trims: false,
            extra: None,
        }
    }
    fn side(&self) -> OrderSide {
        self.entry.side.opposite()
    }
    fn named(&self) -> String {
        entry_text(&self.entry)
    }
    /// What its separate stops on the list close together.
    fn listed_size(&self) -> f64 {
        self.ours.iter().map(|(.., size, _)| size).sum()
    }
    fn how_it_ended(&self) -> &'static str {
        if self.gone {
            "was already closed"
        } else {
            "was cancelled"
        }
    }
    /// Another stop already covers the rest of what filled.
    fn is_partly_covered(&self) -> bool {
        self.size < self.filled * (1. - 1e-9)
    }
    /// The separate stop as the store lists it.
    pub fn listed<'a>(&self, store: &'a Store) -> Option<&'a Order> {
        self.listed_as(store, std::slice::from_ref(self.placed.as_ref()?))
    }
    fn listed_as<'a>(&self, store: &'a Store, placed: &[String]) -> Option<&'a Order> {
        store.orders().iter().find(|order| {
            names(placed, &order.id, order.client_order_id.as_deref())
                && !placed.contains(&order.id)
                && order.symbol == self.entry.symbol
                && order.side == self.side()
                && order.kind == OrderType::StopLoss
                && order.status == OrderStatus::Open
        })
    }
}

/// The attached stop as the venue's own read shows it.
pub struct Attached {
    pub id: String,
    pub price: f64,
    pub tag: Option<String>,
    /// Auto stop loss placed it.
    pub auto: bool,
    pub take_profit: bool,
}
/// Another working stop on the same side. Size 0 covers the whole position.
pub struct Guard {
    pub id: String,
    pub tag: Option<String>,
    pub price: Option<f64>,
    pub size: f64,
    pub auto: bool,
    /// The entry whose attached stop it was, where the venue says.
    pub from: Option<String>,
}

/// What the venue does next.
pub enum Next {
    /// Every entry is dealt with.
    Done,
    Place(Box<PlaceOrderOpts>),
    /// Cancel these separate stops, by ID.
    Drop(Vec<String>),
    /// Move these separate stops to this price.
    Move(Vec<String>, f64),
    /// Its filled part is too small for a stop, so the entry is cancelled without one. Its end is
    /// still read: with what fills meanwhile, that part can be large enough.
    Clear(Box<Order>),
    /// Every entry is dealt with, and some were kept or had ended by themselves.
    Held(VenueError),
}
/// What an ended entry asks for.
pub enum Closed {
    /// It filled whole: read whether its own stop is listed.
    Whole,
    /// A stop for what filled during the cancel.
    Place(Box<PlaceOrderOpts>),
    Next,
}
pub enum Failed {
    /// The command ends with this.
    End(VenueError),
    /// The entry is cancelled without a stop.
    Cancel(Box<Order>),
    /// The next entry goes on.
    GoOn,
}
/// What the venue proved about a failed write.
#[derive(Clone, Copy, Default)]
pub struct Proof {
    /// Nothing was placed or cancelled.
    pub definite: bool,
    /// The venue refuses any stop this small.
    pub too_small: bool,
    /// Another write of the command has no known outcome.
    pub unconfirmed: bool,
}

/// An order left open, and why, in the words the user reads.
#[derive(Clone)]
struct Kept {
    id: String,
    text: String,
}
/// An order that had ended by itself: filled, or not proven cancelled.
#[derive(Clone)]
struct Ended {
    /// `None` when the venue's own journal has its result.
    id: Option<String>,
    error: VenueError,
}

#[derive(Clone)]
pub struct Cover {
    rules: Rules,
    purpose: Purpose,
    pub stage: Stage,
    /// Entries not judged yet.
    pub entries: Vec<Order>,
    /// Every order this command names: a stop it cancels itself is not replaced.
    named: HashSet<String>,
    /// The same orders as the command lists them: their IDs and client IDs.
    targets: Vec<(String, Option<String>)>,
    /// Orders placed again under a new ID, each with the ID the command names for it.
    successors: Vec<(String, String)>,
    /// Entries whose position is still to be read.
    pub judged: Vec<Part>,
    /// Entries that need no stop of their own.
    plain: Vec<Order>,
    parts: VecDeque<Part>,
    /// An entry whose separate stops go at once: its own now replaces them, or they are extra.
    whole: Option<Part>,
    pub now: Option<Part>,
    kept: Vec<Kept>,
    ended_first: Vec<Ended>,
    /// What a lost answer leaves open besides the named orders.
    unproven: Option<String>,
    /// Entries whose own turn began, and why the command ended before their cancel. Another try
    /// could place a second stop, so the engine gets a reason and makes none.
    begun: HashSet<String>,
    ended_by: String,
    /// Orders this command did cancel, named beside a held one.
    cancelled: Vec<String>,
    said: Vec<(Level, String)>,
    /// The command's ending is told in full.
    over: bool,
    /// The venue's past stops were read: a stop they do not show is not asked for again.
    read_history: bool,
    /// The price was asked of the venue, once: what it is, if it answered, and when it was asked.
    read_price: Option<(Option<f64>, f64)>,
    /// The list the entries now judged came with, unless it may leave a stop out.
    pub list: Option<Looked>,
    past: Option<Looked>,
}

fn entry_text(order: &Order) -> String {
    let side = match order.side {
        OrderSide::Buy => "buy",
        OrderSide::Sell => "sell",
    };
    format!("{} {side} at {}", order.symbol, order.price)
}
/// Contracts the store shows on the side `side` opens.
pub(crate) fn stored_position(store: &Store, symbol: &str, side: OrderSide) -> f64 {
    let side = match side {
        OrderSide::Buy => PositionSide::Long,
        OrderSide::Sell => PositionSide::Short,
    };
    store
        .positions()
        .iter()
        .filter(|p| p.symbol == symbol && p.side == side)
        .map(|p| p.contracts.abs())
        .sum()
}
/// The mark price, else the last price, if seen recently enough to say what a stop would do now.
fn fresh_price(store: &Store, symbol: &str, now: f64) -> Option<f64> {
    [StopTriggerType::MarkPrice, StopTriggerType::LastPrice]
        .into_iter()
        .find_map(|reference| fresh_reference(store, symbol, reference, now))
}
/// A size without the noise of a subtraction: 0.033 less 0.015 reads 0.018, not 0.018000000000000002.
fn tidy(size: f64) -> f64 {
    (size * 1e12).round() / 1e12
}
/// The size on the lot grid that never exceeds `amount`, forgiving float noise.
pub fn lot_floor(amount: f64, step: f64) -> f64 {
    let nearest = num::adjust(amount, step);
    if step > 0. && nearest > amount + step * 1e-6 {
        num::adjust(nearest - step, step)
    } else {
        nearest
    }
}

impl Cover {
    /// `targets`: every order a cancel names, with its client ID.
    pub fn new(
        rules: Rules,
        purpose: Purpose,
        entries: Vec<Order>,
        targets: Vec<(String, Option<String>)>,
    ) -> Self {
        let named = targets.iter().map(|(id, _)| id.clone()).collect();
        Self {
            rules,
            purpose,
            stage: Stage::Judging,
            entries,
            named,
            targets,
            successors: Vec::new(),
            judged: Vec::new(),
            plain: Vec::new(),
            parts: VecDeque::new(),
            whole: None,
            now: None,
            kept: Vec::new(),
            ended_first: Vec::new(),
            unproven: None,
            begun: HashSet::new(),
            ended_by: String::new(),
            cancelled: Vec::new(),
            said: Vec::new(),
            over: false,
            read_history: false,
            read_price: None,
            list: None,
            past: None,
        }
    }
    /// The command names `old`, which the venue has since placed again as `new`.
    pub fn stands_for(&mut self, new: String, old: String) {
        self.named.insert(new.clone());
        self.successors.push((new, old));
    }
    /// An entry's ID as the command names it.
    fn named_id(&self, id: &str) -> String {
        let successor = self.successors.iter().find(|(new, _)| new == id);
        successor.map_or(id, |(_, old)| old).to_owned()
    }
    pub fn placing(&self) -> bool {
        matches!(self.stage, Stage::Placing | Stage::Topping)
    }
    pub fn cancels(&self) -> bool {
        self.purpose == Purpose::Cancel
    }
    pub fn keeps(&self) -> bool {
        self.purpose == Purpose::Keep
    }
    pub fn names(&self, id: &str) -> bool {
        self.named.contains(id)
    }
    /// Whether it is looking after this order now: the separate stop, or the smaller one it replaces.
    pub fn handles(&self, order: &Order) -> bool {
        self.now.as_ref().is_some_and(|part| {
            let small = part.smaller.as_ref().map(|(id, _)| id);
            (part.placed.iter().chain(small))
                .any(|id| order.client_order_id.as_ref() == Some(id) || order.id == *id)
        })
    }
    /// The markets it may still write to.
    pub fn symbols(&self) -> impl Iterator<Item = &str> {
        let part = self.judged.iter().chain(&self.parts);
        let part = part.chain(&self.whole).chain(&self.now);
        let entries = self.entries.iter().chain(&self.plain);
        entries
            .chain(part.map(|part| &part.entry))
            .map(|order| order.symbol.as_str())
    }
    /// Notices owed to the trader.
    pub fn take_said(&mut self) -> Vec<(Level, String)> {
        std::mem::take(&mut self.said)
    }
    fn warn(&mut self, text: String) {
        self.said.push((Level::Warn, text));
    }
    fn keep(&mut self, part: &Part, reason: &str) {
        let (entry, filled) = (part.named(), part.filled);
        let text = match self.purpose {
            Purpose::Cancel => held(part, reason),
            Purpose::Edit(_) => format!(
                "Your stop was not changed. {filled} of your {entry} has filled, and {reason}."
            ),
            Purpose::Keep => format!("{filled} of your {entry} has filled, and {reason}."),
        };
        self.hold(&part.entry, text);
    }
    fn hold(&mut self, order: &Order, text: String) {
        let id = self.named_id(&order.id);
        self.kept.push(Kept { id, text });
    }
    fn keep_unread(&mut self, order: &Order) {
        let (entry, venue) = (entry_text(order), self.rules.venue);
        let text = match self.purpose {
            Purpose::Cancel => format!(
                "Your {entry} was not cancelled, because {venue} did not say how much of it has filled: {CANCEL_HELD}"
            ),
            Purpose::Edit(_) => format!(
                "Your stop was not changed, because {venue} did not say how much of your {entry} has filled."
            ),
            Purpose::Keep => format!(
                "{venue} did not say how much of your {entry} has filled, so no stop was added for that part."
            ),
        };
        self.hold(order, text);
    }
    /// One result for each order the command names, in its order, then what is unproven besides:
    /// a journal has one row per write, and a separate stop's comes before its entry's. `sent` is
    /// how each order's own cancel ended; `stop_unproven`, that a separate stop's write did not.
    pub fn outcomes(
        &self,
        sent: &HashMap<String, ElementResult>,
        stop_unproven: bool,
    ) -> Vec<ElementOutcome> {
        let own = self.targets.iter().map(|(id, client)| {
            let ended = self.ended_first.iter().find(|e| e.id.as_ref() == Some(id));
            let result = match ended {
                Some(ended) => ended_result(&ended.error),
                None => sent.get(id).cloned().unwrap_or_else(|| self.unsent(id)),
            };
            (client.clone(), result)
        });
        let waiting = self.now.as_ref().filter(|_| stop_unproven);
        let besides = (self.unproven.clone()).or_else(|| Some(self.lost_stop(waiting?)));
        let besides = besides.map(|text| {
            let mut error = VenueError::new(text).outcome(Outcome::Unknown);
            error.presents = true;
            let error = Box::new(error);
            (None, ElementResult::Unknown { error })
        });
        own.chain(besides)
            .enumerate()
            .map(|(index, (client_order_id, result))| ElementOutcome {
                element: Element {
                    index,
                    client_order_id,
                    role: None,
                },
                result,
            })
            .collect()
    }
    /// Why no cancel went out for this order. One never reached has no reason of its own, so
    /// the engine still gives it its turn.
    fn unsent(&self, id: &str) -> ElementResult {
        let kept = self.kept.iter().find(|kept| kept.id == id);
        let waiting = (self.now.as_ref())
            .filter(|now| self.stage == Stage::Placing && self.named_id(&now.entry.id) == id)
            .map(|part| held(part, &unconfirmed_reason(part)));
        let text = kept.map(|kept| kept.text.clone()).or(waiting);
        let error = text.map(|text| {
            let mut error = VenueError::new(text)
                .kind(ErrorKind::Rejected)
                .outcome(Outcome::Rejected);
            error.presents = true;
            Box::new(error)
        });
        let error = error.or_else(|| {
            let ended = VenueError::new(self.ended_by.clone()).outcome(Outcome::NotSent);
            (self.begun.contains(id)).then(|| Box::new(ended))
        });
        ElementResult::NotSent { error }
    }
    /// What an unanswered write about the separate stop leaves open.
    fn lost_stop(&self, part: &Part) -> String {
        match self.stage {
            Stage::Placing if part.smaller.is_some() => {
                late_fill_bare(part, part.size, "was not confirmed")
            }
            Stage::Topping => late_fill_bare(part, part.size, "was not confirmed"),
            Stage::Dropping | Stage::Retiring => self.both_stops(part),
            _ => format!(
                "A separate stop at {} may still be open. Check your open orders.",
                part.stop
            ),
        }
    }
    /// The write out now cancels the entry, or takes a separate stop back.
    pub fn ends_entry(&self) -> bool {
        matches!(
            self.stage,
            Stage::Clearing | Stage::Dropping | Stage::Retiring
        )
    }
    /// Nothing is left to protect, so no write follows the one out now.
    pub fn finishing(&self) -> bool {
        self.stage == Stage::Next && self.entries.is_empty() && self.parts.is_empty()
    }
    /// The venue called the entry already gone when its cancel arrived.
    pub fn note_gone(&mut self) {
        if self.stage == Stage::Clearing
            && let Some(now) = &mut self.now
        {
            now.gone = true;
        }
    }
    /// An order that needed no stop had ended by itself; the venue's journal has its result.
    pub fn ended_first(&mut self, error: VenueError) {
        self.ended_first.push(Ended { id: None, error });
    }
    fn has_told(&self) -> bool {
        !self.kept.is_empty() || !self.ended_first.is_empty()
    }
    pub fn note_cancelled(&mut self, order: &Order) {
        // The separate stop it takes back is not an order the user named.
        if !matches!(self.stage, Stage::Dropping | Stage::Retiring) {
            self.cancelled.push(entry_text(order));
        }
    }
    /// What went and what stayed. Held orders come last, so the text ends with their reason.
    fn told(&self) -> String {
        let went = match self.cancelled.as_slice() {
            [] => String::new(),
            few @ ([_] | [_, _] | [_, _, _]) => format!("Cancelled: {}. ", few.join(", ")),
            many => format!("{} other orders were cancelled. ", many.len()),
        };
        let ended = self.ended_first.iter().map(|e| e.error.message.as_str());
        let stayed: Vec<_> = ended
            .chain(self.kept.iter().map(|kept| kept.text.as_str()))
            .collect();
        format!("{went}{}", stayed.join(" "))
    }
    /// No write may follow this command's end: the entries never reached are the engine's to
    /// try again.
    fn leave_rest(&mut self) {
        self.entries.clear();
        self.plain.clear();
        self.judged.clear();
        self.parts.clear();
    }
    fn ended_unproven(&self) -> bool {
        let mut ended = self.ended_first.iter();
        ended.any(|e| e.error.outcome == Some(Outcome::Unknown))
    }
    fn kept_error(&mut self) -> VenueError {
        self.over = true;
        let unknown = self.ended_unproven();
        let mut error = VenueError::new(self.told())
            .kind(ErrorKind::Rejected)
            .outcome(if unknown {
                Outcome::Unknown
            } else {
                Outcome::Rejected
            });
        if self.kept.is_empty() && !unknown {
            error.cause_code = Some(ErrorCause::OrderGone);
        }
        error.presents = true;
        error
    }

    /// The entry goes without a stop of its own.
    pub fn plain(&mut self, entry: Order) {
        self.plain.push(entry);
    }
    /// What an entry has filled of `size`, with its attached stop and the stops beside it.
    pub fn judge(
        &mut self,
        entry: Order,
        (filled, size): (f64, f64),
        stop: Option<Attached>,
        guards: impl IntoIterator<Item = Guard>,
    ) {
        let filled = tidy(filled);
        let Some(mut stop) = stop.filter(|stop| filled > size * 1e-9 && !self.names(&stop.id))
        else {
            self.plain.push(entry);
            return;
        };
        if let Purpose::Edit(price) = self.purpose {
            stop.price = price;
        }
        let auto = stop.auto;
        let mut part = Part::new(entry, filled, stop);
        for guard in guards {
            let near = guard.price.is_some_and(|px| part.near(px));
            // Auto stop loss keeps its whole stop itself, wherever it stands.
            part.trims |= guard.size == 0. && (near || (auto && guard.auto));
            self.beside(&mut part, guard);
        }
        if part.trims && (!self.keeps() || part.listed_size() <= filled * (1. + 1e-9)) {
            self.plain.push(part.entry);
            return;
        }
        self.judged.push(part);
    }
    fn beside(&self, part: &mut Part, guard: Guard) {
        let price = guard.price.unwrap_or(part.stop);
        if guard.price.is_some_and(|px| part.near(px)) {
            part.guards.push((guard.size, price));
        }
        let ours = |tag: &String| self.rules.marks(Some(tag), &part.entry.id);
        if let Some(tag) = guard.tag.filter(ours) {
            part.ours.push((guard.id, tag, guard.size, price));
        }
    }
    /// The entry ended with this much filled, not all: only extra separate stops are left to do.
    pub fn ended(&mut self, entry: Order, filled: f64, guards: impl IntoIterator<Item = Guard>) {
        let guards: Vec<_> = guards.into_iter().collect();
        let ours = |guard: &&Guard| self.rules.marks(guard.tag.as_deref(), &entry.id);
        let Some(price) = guards.iter().find(ours).and_then(|guard| guard.price) else {
            self.plain.push(entry);
            return;
        };
        let stop = Attached {
            id: String::new(),
            price,
            tag: None,
            auto: false,
            take_profit: false,
        };
        let mut part = Part::new(entry, tidy(filled), stop);
        part.trims = true;
        for guard in guards {
            self.beside(&mut part, guard);
        }
        self.judged.push(part);
    }
    /// The entry has filled whole. Once its own stop is listed, the separate ones go.
    pub fn filled_whole(&mut self, entry: Order, guards: Vec<Guard>, stops: &mut Stops) {
        let is_ours = |guard: &&Guard| self.rules.marks(guard.tag.as_deref(), &entry.id);
        let ours: Vec<_> = guards.iter().filter(is_ours).collect();
        let Some(stop) = ours.first().and_then(|guard| guard.price) else {
            return;
        };
        let known = &stops.of(&entry.id).own;
        let own = guards.iter().filter(|guard| !is_ours(guard)).any(|guard| {
            guard.from.as_ref() == Some(&entry.id)
                || guard.id == *known
                || (guard.price == Some(stop) && (guard.size - entry.amount).abs() < 1e-9)
        });
        if own {
            let attached = Attached {
                id: String::new(),
                price: stop,
                tag: None,
                auto: false,
                take_profit: false,
            };
            let leaving = ours.iter().map(|guard| guard.id.clone()).collect();
            let filled = entry.amount;
            self.whole = Some(Part {
                leaving,
                ..Part::new(entry, filled, attached)
            });
        } else {
            let filled = entry.amount;
            self.ended(entry, filled, guards);
        }
    }
    /// Whether the venue's history is still to be asked for separate stops that have ended.
    pub fn wants_history(&self, stops: &Stops, now: f64) -> bool {
        !self.read_history
            && self.judged.iter().any(|part| {
                let Some(known) = stops.0.get(&part.entry.id) else {
                    return self.keeps();
                };
                if !self.keeps() {
                    let mut unseen = known.unseen.keys();
                    return unseen.any(|id| part.ours.iter().all(|(_, own, ..)| own != id));
                }
                // One that no longer rests ended somehow, and only the history says how.
                let mut tags = known.sizes.keys();
                let unexplained = tags.any(|tag| {
                    !known.ends.contains_key(tag) && part.ours.iter().all(|(_, own, ..)| own != tag)
                });
                (known.read_at).is_none_or(|at| unexplained || now - at > HISTORY_MS)
            })
    }
    /// The venue's past stops.
    pub fn history(&mut self, rows: &[Past], looked: Looked, stops: &mut Stops, now: f64) {
        self.read_history = true;
        self.past = Some(looked);
        for part in &self.judged {
            let known = stops.of(&part.entry.id);
            known.read_at = Some(now);
            for row in rows {
                if self.rules.marks(Some(&row.tag), &part.entry.id) {
                    known.sizes.entry(row.tag.clone()).or_insert(row.size);
                    known.seen(&row.tag);
                    if let Some(end) = row.end {
                        known.ends.insert(row.tag.clone(), end);
                    }
                }
            }
        }
    }
    /// The symbol whose price the venue is still to be asked for before [`Self::measure`]: a separate
    /// stop has fired, and the store has no fresh price to say whether the next would fire at once.
    pub fn wants_price(&self, stops: &Stops, store: &Store, now: f64) -> Option<String> {
        if self.read_price.is_some() || !self.keeps() {
            return None;
        }
        // A keep has one entry.
        let part = self.judged.first()?;
        let symbol = &part.entry.symbol;
        let has_fired = (stops.0.get(&part.entry.id)).is_some_and(Known::has_fired);
        (has_fired && fresh_price(store, symbol, now).is_none()).then(|| symbol.clone())
    }
    /// The venue's answer to it: the price as of some moment after `asked`, `None` without one.
    pub fn price(&mut self, price: Option<f64>, asked: f64) {
        self.read_price = Some((
            price.filter(|price| price.is_finite() && *price > 0.),
            asked,
        ));
    }
    /// Whether the price has yet to reach the part's stop. Without a fresh one that is not known.
    fn is_ahead(&self, store: &Store, part: &Part, now: f64) -> bool {
        let read = || {
            let (price, asked) = self.read_price?;
            price.filter(|_| now - asked <= FRESH_TICKER_MS)
        };
        fresh_price(store, &part.entry.symbol, now)
            .or_else(read)
            .is_some_and(|price| match part.entry.side {
                OrderSide::Buy => price > part.stop,
                OrderSide::Sell => price < part.stop,
            })
    }
    /// How much of a judged part is still held, so no stop is larger than what it protects.
    /// Either view may trail the fill: a position one of them shows is one to protect.
    pub fn measure(
        &mut self,
        mut part: Part,
        read: f64,
        store: &Store,
        step: f64,
        stops: &mut Stops,
        now: f64,
    ) {
        let held = read.max(stored_position(store, &part.entry.symbol, part.entry.side));
        let known = stops.of(&part.entry.id);
        known.own.clone_from(&part.stop_id);
        for (_, tag, size, _) in &part.ours {
            known.sizes.insert(tag.clone(), *size);
            known.seen(tag);
        }
        known.missing(self.list, self.past);
        for tag in known.sizes.keys() {
            known.replaced = known
                .replaced
                .max(f64::from(self.rules.replaced(tag)) * step);
        }
        // What fired stops did not close: `sure` as the venue says it, `seen` as the position shows it.
        let (mut sure, mut silent) = (0., 0.);
        for (tag, end) in &known.ends {
            let size = known.sizes.get(tag).copied().unwrap_or_default();
            match end {
                End::Fired {
                    closed: Some(closed),
                } => sure += (size - closed).max(0.),
                End::Fired { closed: None } => silent += size,
                End::Cancelled => {}
            }
        }
        let seen = known.held.map_or(0., |(held_before, filled_before)| {
            let expected = held_before - silent + (part.filled - filled_before).max(0.);
            (held - expected.max(0.)).clamp(0., silent)
        });
        known.held = Some((held + silent, part.filled));
        known.filled = known.filled.max(part.filled);
        let most = known.filled;
        known.replaced += known.twice(most, step);
        let looked = self.list.map(|list| list.at);
        // Either view can trail a stop that has just fired, so the smaller one tells.
        let left = match store.loaded().positions {
            true => stored_position(store, &part.entry.symbol, part.entry.side).min(read),
            false => read,
        };
        let mut gone_since = false;
        if part.ours.is_empty()
            && held > 0.
            && known.unseen.is_empty()
            && let Some(now) = looked
            && let Some(trimmed) = known.trimmed.take()
        {
            // The one that was to stay is gone too. Gone right after, no one meant the part to have
            // none; seen later, it can be the trader's own cancel, so that is only told. Beside a
            // smaller position it may have fired, and only the history says which.
            let ends: Vec<_> = trimmed
                .stays
                .iter()
                .map(|tag| known.ends.get(tag))
                .collect();
            let has_fired = ends
                .iter()
                .any(|end| matches!(end, Some(End::Fired { .. })));
            let is_cancelled = ends.iter().all(|end| *end == Some(&End::Cancelled));
            let is_late = now - trimmed.at > LAND_MS;
            let has_shrunk = left < trimmed.held - step / 2.;
            if has_shrunk && !has_fired && !is_cancelled && !is_late {
                if self.keeps() {
                    let reason = format!(
                        "{} has not said yet how its separate stop ended",
                        self.rules.venue
                    );
                    self.keep(&part, &reason);
                }
                known.trimmed = Some(trimmed);
            } else if !has_fired && is_late {
                gone_since = true;
            } else if !has_fired {
                known.replaced = known.sizes.values().sum::<f64>() - known.fired();
            }
        }
        let given = known.sizes.values().sum::<f64>() - known.replaced;
        let standing: f64 = part
            .guards
            .iter()
            .filter(|(size, price)| self.works(*size, *price, held, part.entry.side))
            .map(|(size, _)| size)
            .sum();
        part.held = held;
        let fired = known.fired();
        let need = match held > 0. {
            true => (most - (fired - sure - seen).max(0.)).max(0.),
            false => 0.,
        };
        let bare = lot_floor((need.min(held) - standing).max(0.), step);
        if gone_since && bare > 0. {
            // Word for word as ApeX says it, so hosts have it in every language.
            let text = format!(
                "{bare} of your {} order has filled and has no stop. Place a stop for {bare}.",
                part.entry.symbol
            );
            self.said.push((Level::Warn, text));
        }
        let standing = match self
            .keeps()
            .then(|| self.extra(&part, need, step))
            .flatten()
        {
            Some(Extra::Go(leaving)) => {
                let gone = |(id, ..): &&(String, String, f64, f64)| leaving.contains(id);
                let out = part.ours.iter().filter(gone);
                let counted: f64 = out
                    .filter(|(.., size, price)| {
                        part.near(*price) && self.works(*size, *price, held, part.entry.side)
                    })
                    .map(|(.., size, _)| size)
                    .sum();
                let mut going = part.clone();
                part.ours.retain(|(id, ..)| !leaving.contains(id));
                if !part.ours.is_empty() {
                    let stays = part.ours.iter().map(|(_, tag, ..)| tag.clone()).collect();
                    known.trimmed = looked.map(|at| Trimmed {
                        at,
                        held: left,
                        stays,
                    });
                }
                going.extra = Some(extra_text(&part, held));
                going.leaving = leaving;
                self.whole = Some(going);
                standing - counted
            }
            Some(Extra::Renew) => {
                part.size = lot_floor(need.min(held), step);
                part.leaving = part.ours.iter().map(|(id, ..)| id.clone()).collect();
                part.retires = given + part.size - most;
                let replaced = known.replaced + part.retires;
                part.replaced = (replaced, (replaced / step).round() as u32);
                part.extra = Some(extra_text(&part, held));
                self.parts.push_back(part);
                return;
            }
            None => standing,
        };
        if part.trims {
            self.plain.push(part.entry);
            return;
        }
        let room = held - standing;
        // One that may still land leaves nothing to say about the part it was for.
        if !known.unseen.is_empty() && room > step / 2. {
            self.keep(&part, &unconfirmed_reason(&part));
            if !self.keeps() {
                return;
            }
        }
        // `given` counts a stop placed again too, so all that fired ones left open is added back.
        part.size = lot_floor((part.filled - given + sure + seen).min(room).max(0.), step);
        let vain = (sure + seen - known.refired).max(0.);
        if self.keeps() && known.has_fired() && part.size > 0. {
            // One that met the rest of the trader's own order counts as filled, and that order fills by as
            // much. Past its price the next one would fire at once and do the same again. A position that
            // only looks too large may be another trade's.
            if self.is_ahead(store, &part, now) && seen <= 0. && (vain <= 0. || !known.placed_again)
            {
                known.placed_again |= vain > 0.;
                known.refired += vain;
            } else {
                if part.size > known.told_open * (1. + 1e-9) {
                    known.told_open = part.size;
                    let text = format!(
                        "Your separate stop at {} was triggered, but {} of your {} is still open without a stop. Check your position now.",
                        part.stop,
                        part.size,
                        part.named()
                    );
                    self.said.push((Level::Warn, text));
                }
                part.size = 0.;
            }
        }
        // Ours that no longer work beside a larger position, where the trader left them.
        let mut small = 0.;
        let mut leaving = Vec::new();
        for (id, _, size, price) in &part.ours {
            if *price == part.stop && !self.works(*size, *price, held, part.entry.side) {
                small += size;
                leaving.push(id.clone());
            }
        }
        // One for all of it, where that is better than what rests.
        let all = lot_floor((part.size + small).min(room), step);
        if small > 0. && all > small * (1. + 1e-9) && self.places(all, &part) {
            part.size = all;
            part.leaving = leaving;
            part.retires = small;
            let replaced = known.replaced + small;
            part.replaced = (replaced, (replaced / step).round() as u32);
        } else if small > 0. && part.size <= 0. && self.cancels() && self.places(small, &part) {
            // It may be refused when it fires, and so would another of its size.
            self.plain.push(part.entry);
            return;
        }
        if part.replaced.1 == 0 && step > 0. {
            part.replaced = (known.replaced, (known.replaced / step).round() as u32);
        }
        let moves = matches!(self.purpose, Purpose::Edit(_)) && !part.ours.is_empty();
        let works = self.places(part.size, &part);
        if part.leaving.is_empty() && !works {
            part.size += small;
        }
        // A cancel looks again at a part too small for a stop, once its entry has ended.
        if moves || (part.size > 0. && (works || self.cancels())) {
            self.parts.push_back(part);
        } else {
            if part.size > 0. && !known.told_small {
                known.told_small = true;
                self.warn(self.too_small(&part));
            }
            self.plain.push(part.entry);
        }
    }
    /// What to do about separate stops that together close more than the `need`ed part: one landed
    /// late, or another client did not see it yet. All here are listed, so what stays covers the
    /// part before anything goes.
    fn extra(&self, part: &Part, need: f64, step: f64) -> Option<Extra> {
        let (slack, listed) = (step * 1e-6, part.listed_size());
        if part.ours.is_empty() || listed - need < step - slack {
            return None;
        }
        let mut order: Vec<_> = part.ours.iter().collect();
        // One left at an older price goes first, then the largest that can. The client ID settles the
        // rest, so that two clients never each take another one.
        order.sort_by(|(_, tag, one, at), (_, with, other, to)| {
            let exact = |price: &f64| *price == part.stop;
            (exact(at).cmp(&exact(to)))
                .then(other.total_cmp(one))
                .then(tag.cmp(with))
        });
        // One that fits by itself, such as after a restart in the middle of a replacement, stays alone.
        let side = part.entry.side;
        let fits = |(_, _, size, price): &&&(String, String, f64, f64)| {
            *price == part.stop
                && (need - slack..need + step - slack).contains(size)
                && self.works(*size, *price, part.held, side)
        };
        if let Some((one, ..)) = order.iter().rfind(fits) {
            let others = order.iter().map(|(id, ..)| id).filter(|id| *id != one);
            return Some(Extra::Go(others.cloned().collect()));
        }
        let (mut left, mut leaving, mut stays) = (listed, Vec::new(), Vec::new());
        for (id, _, size, price) in order {
            if left - size >= need - slack {
                left -= size;
                leaving.push(id.clone());
            } else {
                stays.push((*size, *price));
            }
        }
        let works = (stays.iter()).all(|(size, price)| self.works(*size, *price, part.held, side));
        if works && left - need < step - slack {
            return Some(Extra::Go(leaving));
        }
        // No choice of them fits, so one for all of it goes first.
        if !part.trims && self.closes(need, part.stop, part.held, (self.rules.least)(side)) {
            return Some(Extra::Renew);
        }
        (works && !leaving.is_empty()).then_some(Extra::Go(leaving))
    }
    /// Whether a listed stop this size is sure to close when it fires.
    fn works(&self, size: f64, price: f64, held: f64, entry: OrderSide) -> bool {
        self.closes(size, price, held, (self.rules.least)(entry))
    }
    /// Whether one of this size is placed for the part.
    fn places(&self, size: f64, part: &Part) -> bool {
        let least = match self.cancels() {
            true => self.rules.last_resort,
            false => (self.rules.least)(part.entry.side),
        };
        self.closes(size, part.stop, part.held, least)
    }
    fn closes(&self, size: f64, price: f64, held: f64, least: f64) -> bool {
        size * price >= least * (1. - 1e-9) || size >= held * (1. - 1e-9)
    }
    fn too_small(&self, part: &Part) -> String {
        format!(
            "{} of your {} has filled. That is too small for a stop on {}, so it has none until more fills.",
            part.size,
            part.named(),
            self.rules.venue
        )
    }
    /// The entry goes without a separate stop, as [`Next::Clear`] says.
    fn clear_bare(&mut self, store: Option<&Store>, mut part: Part) -> Box<Order> {
        part.placed = None;
        part.bare = true;
        self.begun.insert(self.named_id(&part.entry.id));
        let live = store.and_then(|store| store.order(&part.entry.id));
        let entry = live.unwrap_or(&part.entry).to_owned();
        self.now = Some(part);
        self.stage = Stage::Clearing;
        Box::new(entry)
    }
    /// Judging is over: these can be cancelled at once.
    pub fn end_judging(&mut self) -> Vec<Order> {
        self.stage = Stage::Next;
        let plain = std::mem::take(&mut self.plain);
        if self.cancels() { plain } else { Vec::new() }
    }
    /// A judging read was never answered, so nothing unread is cancelled.
    pub fn unread(&mut self) {
        for part in std::mem::take(&mut self.judged) {
            self.keep_unread(&part.entry);
        }
        for order in std::mem::take(&mut self.entries) {
            self.keep_unread(&order);
        }
    }

    /// The next filled part's stop, once the last entry is dealt with.
    pub fn next(
        &mut self,
        store: &Store,
        stops: &mut Stops,
        now: f64,
        mut mint: impl FnMut(Option<&str>) -> Result<String, String>,
    ) -> Next {
        match (self.stage, self.now.take()) {
            (Stage::Moving, Some(part)) => self.parts.push_front(part),
            // The one that replaces them is listed, so the smaller ones go, and then the entry.
            (Stage::Retiring, Some(mut part)) => {
                let leaving = std::mem::take(&mut part.leaving);
                if !leaving.is_empty() {
                    self.now = Some(part);
                    return Next::Drop(leaving);
                }
                part.retires = 0.;
                self.said
                    .extend(part.extra.take().map(|text| (Level::Info, text)));
                if self.cancels() {
                    let entry = store
                        .order(&part.entry.id)
                        .unwrap_or(&part.entry)
                        .to_owned();
                    self.now = Some(part);
                    self.stage = Stage::Clearing;
                    return Next::Clear(Box::new(entry));
                }
            }
            (Stage::Dropping, Some(part)) => {
                self.said.extend(part.extra.map(|text| (Level::Info, text)));
            }
            (Stage::Topping, Some(part)) if part.bare => {
                let text = cancelled_text(&part, &covered(&part));
                self.said.push((Level::Info, text));
            }
            _ => {}
        }
        self.stage = Stage::Next;
        if let Some(mut part) = self.whole.take() {
            let leaving = std::mem::take(&mut part.leaving);
            self.now = Some(part);
            self.stage = Stage::Dropping;
            return Next::Drop(leaving);
        }
        while let Some(mut part) = self.parts.pop_front() {
            if let Purpose::Edit(price) = self.purpose {
                let ours = std::mem::take(&mut part.ours);
                let moving = ours.into_iter().filter(|(.., at)| *at != price);
                let moving: Vec<_> = moving.map(|(id, ..)| id).collect();
                if !moving.is_empty() {
                    self.now = Some(part);
                    self.stage = Stage::Moving;
                    return Next::Move(moving, price);
                }
            }
            if part.size <= 0. {
                continue;
            }
            if !self.places(part.size, &part) {
                if !self.cancels() {
                    continue;
                }
                return Next::Clear(self.clear_bare(Some(store), part));
            }
            match mint(part.tag.as_deref()) {
                Ok(id) => {
                    let id = self.rules.tie(id, &part.entry.id, part.replaced.1);
                    part.placed = Some(id.clone());
                    let known = stops.of(&part.entry.id);
                    known.sent(&id, part.size, part.retires, now);
                    known.replaced += part.retires;
                    let stop = separate_stop(&part, part.size, id);
                    self.begun.insert(self.named_id(&part.entry.id));
                    self.now = Some(part);
                    self.stage = Stage::Placing;
                    return Next::Place(stop);
                }
                Err(error) => self.keep(
                    &part,
                    &format!("a separate stop for that part could not be made ({error})"),
                ),
            }
        }
        if self.has_told() {
            Next::Held(self.kept_error())
        } else {
            Next::Done
        }
    }
    /// A list shows the separate stop: its entry, if that is to be cancelled now, or the smaller
    /// stop it replaces.
    pub fn shown(&mut self, store: &Store, stops: &mut Stops) -> Option<Order> {
        if let Some(part) = &self.now
            && let Some(id) = &part.placed
        {
            stops.of(&part.entry.id).seen(id);
        }
        if !self.now.as_ref()?.leaving.is_empty() {
            self.stage = Stage::Retiring;
            return None;
        }
        if !self.cancels() {
            self.now = None;
            self.stage = Stage::Next;
            return None;
        }
        if self.now.as_ref()?.smaller.is_some() {
            return self.larger_shown(store);
        }
        let part = self.now.as_ref()?;
        self.stage = Stage::Clearing;
        Some(
            store
                .order(&part.entry.id)
                .unwrap_or(&part.entry)
                .to_owned(),
        )
    }
    /// The stop for all that filled is listed, so the smaller one can go.
    fn larger_shown(&mut self, store: &Store) -> Option<Order> {
        let part = self.now.as_ref()?;
        let (id, _) = part.smaller.as_ref()?;
        let small = part.listed_as(store, std::slice::from_ref(id)).cloned();
        let text = cancelled_text(part, &covered(part));
        self.said.push((Level::Info, text));
        self.stage = Stage::Dropping;
        if small.is_none() {
            self.now = None;
            self.stage = Stage::Next;
        }
        small
    }
    /// The ended entry's own total.
    pub fn closed(
        &mut self,
        total: f64,
        step: f64,
        stops: &mut Stops,
        now: f64,
        mint: impl FnOnce(Option<&str>) -> Result<String, String>,
    ) -> Closed {
        let Some(mut part) = self.now.take() else {
            return Closed::Next;
        };
        let bare = part.bare;
        // Filled whole: its own stop works now, so the separate one goes once that shows.
        if total >= part.entry.amount * (1. - 1e-9) {
            if part.gone {
                let sizes = Some((part.entry.amount, part.entry.amount));
                self.ended_first.push(Ended {
                    id: Some(self.named_id(&part.entry.id)),
                    error: already_filled(&part.entry.symbol, sizes),
                });
            }
            if bare {
                self.stage = Stage::Next;
                return Closed::Next;
            }
            self.now = Some(part);
            return Closed::Whole;
        }
        self.stage = Stage::Next;
        let late = lot_floor((total - part.filled).max(0.), step);
        let mut missed = late;
        if bare {
            // Nothing covers the first part either, so one stop is for both.
            missed = lot_floor(part.size + late, step);
            part.filled = lot_floor(total, step);
            part.size = missed;
        }
        part.held += late;
        let small = !self.places(missed, &part);
        // With nothing more filled, what made the part too small still stands.
        if bare && (late <= 0. || small) {
            let what = if part.is_partly_covered() {
                format!("{missed} of it")
            } else {
                "That".into()
            };
            self.warn(cancelled_text(
                &part,
                &format!(
                    "{what} is too small for a stop on {}, so it has no stop.",
                    self.rules.venue
                ),
            ));
            return Closed::Next;
        }
        // The separate stop worked only as the whole position, which it no longer is. One for all of
        // it goes first; the small one follows once that is listed.
        if late > 0. && !bare && !self.works(part.size, part.stop, part.held, part.entry.side) {
            let all = lot_floor(part.size + late, step);
            if !self.places(all, &part) {
                self.warn(late_fill_small(&part, late, self.rules.venue));
                return Closed::Next;
            }
            part.filled = lot_floor(total, step);
            let small = std::mem::replace(&mut part.size, all);
            part.smaller = part.placed.take().map(|id| (id, small));
            part.retires = small;
            let Ok(id) = mint(part.tag.as_deref()) else {
                self.warn(late_fill_bare(&part, all, NOT_SENT));
                return Closed::Next;
            };
            // The smaller one's size is this one's now, so it is not counted twice.
            let known = stops.of(&part.entry.id);
            known.replaced += small;
            part.replaced = (known.replaced, (known.replaced / step).round() as u32);
            let id = self.rules.tie(id, &part.entry.id, part.replaced.1);
            known.sent(&id, all, small, now);
            part.placed = Some(id.clone());
            let stop = separate_stop(&part, all, id);
            self.now = Some(part);
            self.stage = Stage::Placing;
            return Closed::Place(stop);
        }
        let mut covers = "the filled part".to_owned();
        let mut next = Closed::Next;
        if missed > 0. && small {
            covers = format!("{} of it", part.size);
            self.warn(format!(
                "Your {} filled {missed} more while it was being cancelled. That is too small for a stop on {}, so it has no stop.",
                part.named(),
                self.rules.venue
            ));
        } else if missed > 0. {
            match mint(part.tag.as_deref()) {
                Ok(id) => {
                    let id = self.rules.tie(id, &part.entry.id, part.replaced.1);
                    let known = stops.of(&part.entry.id);
                    known.sent(&id, missed, 0., now);
                    part.placed = Some(id.clone());
                    next = Closed::Place(separate_stop(&part, missed, id));
                    self.stage = Stage::Topping;
                }
                Err(_) => self.warn(late_fill_bare(&part, missed, NOT_SENT)),
            }
        }
        // A part with no stop was told already, or is once its stop is answered.
        if !bare {
            let mut text = format!(
                "Your {} {} after {total} filled. A separate stop at {} covers {covers}.",
                part.named(),
                part.how_it_ended(),
                part.stop
            );
            if part.take_profit {
                text.push_str(TAKE_PROFIT_GONE);
            }
            self.said.push((Level::Info, text));
        }
        if self.stage == Stage::Topping {
            part.size = missed;
            self.now = Some(part);
        }
        next
    }
    /// The entry filled whole. Its own stop still listed is the one that stays: true when the
    /// separate one goes.
    pub fn whole(&mut self, both_listed: bool) -> bool {
        if both_listed {
            self.stage = Stage::Dropping;
        } else {
            self.stage = Stage::Next;
            if let Some(part) = &self.now {
                self.warn(self.both_stops(part));
            }
        }
        both_listed
    }
    /// Nobody said how the cancelled entry ended. `whole`: it did fill, but its stop is unread.
    /// `said`: the venue's own words when it called the entry already gone.
    pub fn end_unread(&mut self, whole: bool, said: &str) {
        let Some(part) = self.now.take() else {
            return;
        };
        self.stage = Stage::Next;
        self.warn(if whole {
            self.both_stops(&part)
        } else {
            format!(
                "Your {} {}. {}, but {} did not confirm whether more filled. Check your position and its stop.",
                part.named(),
                part.how_it_ended(),
                self.so_far(&part),
                self.rules.venue
            )
        });
        if !whole && part.gone {
            self.ended_first.push(Ended {
                error: closed_unconfirmed(&part.entry.symbol, said, false),
                id: Some(self.named_id(&part.entry.id)),
            });
        }
    }
    /// Says otherwise what [`Self::end_unread`] told of an entry its cancel did not find, for a venue
    /// where that does not prove it closed.
    pub fn retell_last(&mut self, error: VenueError) {
        if let Some(last) = self.ended_first.last_mut() {
            last.error = error;
        }
    }
    /// What stands behind the part that had filled when the entry's cancel was sent.
    fn so_far(&self, part: &Part) -> String {
        if !part.bare {
            return format!(
                "A separate stop at {} covers the {} that had filled",
                part.stop, part.filled
            );
        }
        let what = if part.is_partly_covered() {
            format!("{} of what had filled", part.size)
        } else {
            format!("The {} that had filled", part.size)
        };
        format!(
            "{what} is too small for a stop on {}, so it has no stop",
            self.rules.venue
        )
    }
    /// Nobody can say whether the separate stop rests, so it counts as missing and is not sent
    /// again.
    pub fn unconfirmed(&mut self) -> VenueError {
        if let Some(part) = self.now.take() {
            let lost = self.lost_stop(&part);
            self.unproven = Some(lost.clone());
            // Its entry is gone, so nothing is held.
            if part.smaller.is_some() {
                let mut error = VenueError::new(lost).outcome(Outcome::Unknown);
                error.presents = true;
                return self.end_told(error);
            }
            self.keep(&part, &unconfirmed_reason(&part));
        }
        self.leave_rest();
        let mut error = self.kept_error();
        error.outcome = Some(Outcome::Unknown);
        error
    }
    /// What the trader is told if the write now going out is lost.
    pub fn if_lost(&self) -> Option<String> {
        let lost = VenueError::new(crate::UNKNOWN_OUTCOME_TEXT).outcome(Outcome::Unknown);
        match self
            .clone()
            .failed(lost, Proof::default(), None, &mut Stops::default())
        {
            Failed::End(error) => error.presents.then_some(error.message),
            _ => None,
        }
    }

    /// A failed write inside a cancel.
    pub fn failed(
        &mut self,
        mut error: VenueError,
        proof: Proof,
        store: Option<&Store>,
        stops: &mut Stops,
    ) -> Failed {
        if self.over {
            return Failed::End(error);
        }
        let words = error.message.clone();
        self.ended_by.clone_from(&words);
        // Once the entry is gone, a stop that fails is told and holds nothing.
        let topping = (self.now.as_ref()).is_some_and(|part| part.smaller.is_some());
        let stage = match self.stage {
            Stage::Placing if topping => Stage::Topping,
            stage => stage,
        };
        match stage {
            // Proven refused or unsent: the entry is open as before, with its separate stop.
            Stage::Clearing if proof.definite && self.now.is_some() => {
                if let Some(part) = self.now.take() {
                    let stays = if part.bare { "" } else { " and stays" };
                    let covered = self.so_far(&part);
                    let text = format!(
                        "Your {} was not cancelled, so it is still open. {covered}{stays}. {words}",
                        part.named(),
                    );
                    self.hold(&part.entry, text);
                }
                self.stage = Stage::Next;
                Failed::GoOn
            }
            // The orders that needed no stop failed: the rest are still judged and told.
            Stage::Judging | Stage::Next | Stage::Moving | Stage::Clearing | Stage::Closing => {
                if self.stage == Stage::Moving {
                    self.parts.extend(self.now.take());
                }
                if let Some(part) = self.now.take() {
                    let covered = format!("{}.", self.so_far(&part));
                    error.message = format!(
                        "{CANCEL_UNCONFIRMED}{} wasn’t confirmed, so it may still be open. {covered} {words}",
                        part.named(),
                    );
                    self.unproven = Some(covered);
                    error.outcome = Some(Outcome::Unknown);
                    error.presents = true;
                }
                self.leave_rest();
                if self.has_told() {
                    // Kept text replaces the engine's own, so it says the unconfirmed part itself.
                    if !error.presents {
                        let unconfirmed = proof.unconfirmed || self.ended_unproven();
                        error.message = if unconfirmed || error.outcome == Some(Outcome::Unknown) {
                            crate::UNKNOWN_OUTCOME_TEXT.into()
                        } else {
                            format!("{}.", words.trim_end_matches('.'))
                        };
                    }
                    error.message = format!("{} {}", error.message, self.told());
                    error.presents = true;
                }
                self.over = true;
                Failed::End(error)
            }
            // The larger one is listed; the smaller one may rest beside it.
            Stage::Retiring => {
                if let Some(mut part) = self.now.take() {
                    let both = self.both_stops(&part);
                    self.warn(both.clone());
                    part.extra = None;
                    if proof.definite {
                        self.now = Some(part);
                        return Failed::GoOn;
                    }
                    self.unproven = Some(both);
                }
                self.end_with_kept(error)
            }
            Stage::Placing if proof.definite => {
                let Some(part) = self.now.take() else {
                    return Failed::End(error);
                };
                stops.forget(&part);
                if proof.too_small && self.cancels() {
                    return Failed::Cancel(self.clear_bare(store, part));
                }
                self.stage = Stage::Next;
                let reason = if error.outcome == Some(Outcome::NotSent) {
                    format!("a separate stop for that part could not be sent ({words})")
                } else {
                    format!(
                        "{} refused a separate stop for that part ({words})",
                        self.rules.venue
                    )
                };
                self.keep(&part, &reason);
                Failed::GoOn
            }
            // Its time ran out before it was sent, so no stop rests.
            Stage::Placing if error.outcome == Some(Outcome::NotSent) => {
                if let Some(part) = self.now.take() {
                    stops.forget(&part);
                    let reason =
                        format!("a separate stop for that part could not be sent ({words})");
                    self.keep(&part, &reason);
                }
                self.leave_rest();
                let mut told = self.kept_error();
                told.kind = error.kind;
                Failed::End(told)
            }
            Stage::Placing => {
                let mut told = self.unconfirmed();
                told.kind = error.kind;
                Failed::End(told)
            }
            Stage::Topping => {
                if let Some(part) = self.now.take() {
                    let why = match error.outcome {
                        Some(Outcome::NotSent) => NOT_SENT.to_owned(),
                        _ if proof.definite => format!("was refused by {}", self.rules.venue),
                        _ => "was not confirmed".into(),
                    };
                    let late = late_fill_bare(&part, part.size, &why);
                    if proof.definite {
                        stops.forget(&part);
                        self.warn(late);
                        self.stage = Stage::Next;
                        return Failed::GoOn;
                    }
                    self.unproven = Some(late.clone());
                    error.message = late;
                    error.presents = true;
                }
                self.end_with_kept(error)
            }
            Stage::Dropping => {
                if let Some(part) = self.now.take() {
                    self.warn(self.both_stops(&part));
                    if proof.definite {
                        self.stage = Stage::Next;
                        return Failed::GoOn;
                    }
                    self.unproven = Some(self.both_stops(&part));
                }
                self.end_with_kept(error)
            }
        }
    }
    fn both_stops(&self, part: &Part) -> String {
        if part.extra.is_some() {
            return format!(
                "An extra separate stop for your {} may still be open. Check your open orders.",
                part.named()
            );
        }
        if part.smaller.is_some() || part.retires > 0. {
            return format!(
                "A separate stop at {} covers what filled of your {}. The smaller one before it may still be open too. Check your open orders.",
                part.stop,
                part.named()
            );
        }
        let when = match self.cancels() {
            true => " before it could be cancelled",
            false => "",
        };
        format!(
            "Your {} filled completely{when}, so its own stop is working. The separate stop at {} may still be open too. Check your open orders.",
            part.named(),
            part.stop
        )
    }
    fn end_with_kept(&mut self, error: VenueError) -> Failed {
        Failed::End(self.end_told(error))
    }
    fn end_told(&mut self, mut error: VenueError) -> VenueError {
        self.over = true;
        self.leave_rest();
        if self.has_told() {
            error.message = format!("{} {}", error.message, self.told());
            error.presents = true;
        }
        error
    }
}

const NOT_SENT: &str = "could not be sent";
/// What to do about extra separate stops.
enum Extra {
    /// These go. The others cover the part.
    Go(Vec<String>),
    /// One for all of it goes first, then all of these.
    Renew,
}
fn extra_text(part: &Part, held: f64) -> String {
    let named = part.named();
    if held <= 0. {
        return format!(
            "Your position is closed, so the separate stop for your {named} was cancelled."
        );
    }
    format!(
        "More than one separate stop was open for the filled part of your {named}. The extra one was cancelled, and the filled part keeps its stop at {}.",
        part.stop
    )
}
fn late_fill_bare(part: &Part, size: f64, why: &str) -> String {
    if let Some((_, smaller)) = &part.smaller {
        let none = format!(
            "A stop for all of it {why}. The one before it is for {smaller} only, too small beside the rest. Check your position and its stop."
        );
        return cancelled_text(part, &none);
    }
    if part.bare {
        let none = format!("A stop for {size} of it {why}. Check your position and its stop.");
        return cancelled_text(part, &none);
    }
    format!(
        "Your {} filled {size} more while it was being cancelled, and a stop for that part {why}. Check your position and its stop.",
        part.named()
    )
}
fn held(part: &Part, reason: &str) -> String {
    format!(
        "Your {} was not cancelled. {} of it has filled, and {reason}: {CANCEL_HELD}",
        part.named(),
        part.filled
    )
}
fn unconfirmed_reason(part: &Part) -> String {
    format!(
        "a separate stop at {} for that part wasn’t confirmed, so it may still be open. Check your open orders",
        part.stop
    )
}
fn ended_result(error: &VenueError) -> ElementResult {
    let told = Box::new(error.clone());
    if error.outcome == Some(Outcome::Unknown) {
        ElementResult::Unknown { error: told }
    } else {
        ElementResult::NotSent { error: Some(told) }
    }
}
const TAKE_PROFIT_GONE: &str =
    " Its take profit was cancelled with the order, so add one if you still want it.";
fn cancelled_text(part: &Part, stop: &str) -> String {
    format!(
        "Your {} {} after {} filled. {stop}{}",
        part.named(),
        part.how_it_ended(),
        part.filled,
        if part.take_profit {
            TAKE_PROFIT_GONE
        } else {
            ""
        }
    )
}
/// What the one stop for a part that was too small at first covers.
fn covered(part: &Part) -> String {
    if part.is_partly_covered() {
        format!(
            "A separate stop at {} covers {} of it.",
            part.stop, part.size
        )
    } else {
        format!("A separate stop at {} covers the filled part.", part.stop)
    }
}
fn late_fill_small(part: &Part, size: f64, venue: &str) -> String {
    format!(
        "Your {} filled {size} more while it was being cancelled. {venue} does not run stops this small, so part or all of what filled has no working stop. Check your position and its stop.",
        part.named()
    )
}

/// An entry ended after a part fill and took its stop along, with no cancel here protecting it.
/// The warning when what filled is held and no other stop covers it.
pub fn bare_after_cut(
    store: &Store,
    id: &str,
    symbol: &str,
    side: OrderSide,
    (filled, size): (f64, f64),
) -> Option<String> {
    let filled = tidy(filled);
    let covered = store
        .orders()
        .iter()
        .filter(|order| {
            order.id != id
                && order.parent_id.as_deref() != Some(id)
                && order.kind == OrderType::StopLoss
                && order.symbol == symbol
                && order.side != side
                && order.status == OrderStatus::Open
        })
        .map(|order| match order.amount {
            0.0 => f64::INFINITY,
            amount => amount,
        })
        .sum::<f64>();
    (stored_position(store, symbol, side) > 0. && covered < filled * (1. - 1e-9)).then(|| {
        format!(
            "Your {symbol} order was cancelled after {filled} of {size} filled, and its stop was cancelled with it. The filled part has no stop. Add one now."
        )
    })
}

/// A sized, reduce-only stop at the attached stop's own price.
fn separate_stop(part: &Part, amount: f64, client_order_id: String) -> Box<PlaceOrderOpts> {
    Box::new(PlaceOrderOpts {
        symbol: part.entry.symbol.clone(),
        kind: OrderType::StopLoss,
        side: part.side(),
        price: Some(part.stop),
        amount,
        reduce_only: Some(true),
        client_order_id: Some(client_order_id),
        time_in_force: None,
        trigger_price: None,
        stop_loss: None,
        take_profit: None,
        trigger_type: None,
        tp_trigger_type: None,
        sl_trigger_type: None,
        close: None,
        stp_mode: None,
        max_slippage_pct: None,
        bybit_bbo: None,
        bybit_slippage_tolerance_ticks: None,
        implied_volatility: None,
        // It never grows with the position.
        attached_stop_scope: Some(AttachedStopScope::Order),
        replaces_order_id: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULES: Rules = Rules {
        venue: "Hyperliquid",
        least: |_| 10.,
        last_resort: 10.,
        keep: 10,
    };

    fn entry() -> Order {
        let mut entry = crate::model::CancelOrderRef {
            id: "9".into(),
            symbol: "BTCUSDT".into(),
        }
        .limit_stand_in();
        entry.price = 99.;
        entry.amount = 3.;
        entry
    }
    fn attached() -> Option<Attached> {
        Some(Attached {
            id: "10".into(),
            price: 80.,
            tag: None,
            auto: false,
            take_profit: false,
        })
    }

    #[test]
    fn a_stop_under_the_least_value_counts_only_as_the_whole_position() {
        for (held, placed) in [(0.1, Some(0.1)), (2., None)] {
            let store = Store::default();
            let mut stops = Stops::default();
            let mut cover = Cover::new(RULES, Purpose::Cancel, vec![], vec![]);
            cover.judge(entry(), (0.1, 3.), attached(), []);
            let part = cover.judged.pop().unwrap();
            cover.measure(part, held, &store, 0.1, &mut stops, 0.);
            let size = match cover.next(&store, &mut stops, 0., |_| Ok("id".into())) {
                Next::Place(stop) => Some(stop.amount),
                _ => None,
            };
            assert_eq!(size, placed, "{held} held");
        }
    }

    #[test]
    fn a_client_id_carries_its_entry_and_what_it_replaced() {
        let minted = format!("0x{}", "a".repeat(32));
        let id = RULES.tie(minted.clone(), "9", 12);
        assert_eq!(id.len(), minted.len());
        assert_eq!((&id[..10], &id[28..]), (&minted[..10], &minted[28..]));
        assert!(RULES.marks(Some(&id), "9") && !RULES.marks(Some(&id), "10"));
        assert_eq!(RULES.replaced(&id), 12);
        assert!(!RULES.marks(Some(&minted), "9") && !RULES.marks(None, "9"));
        assert!(!RULES.marks(Some("0x"), "9"));
    }

    /// No cancel of it was even begun, and its separate stop may rest: without a reason of its
    /// own the engine would try the entry again and could place a second stop.
    #[test]
    fn an_entry_with_a_separate_stop_never_asks_for_another_try() {
        let targets = ["9", "20"].map(|id| (id.to_owned(), None));
        let mut cover = Cover::new(RULES, Purpose::Cancel, vec![], targets.into());
        cover.begun.insert("9".into());
        cover.ended_by = "why".into();
        let rows = cover.outcomes(&HashMap::new(), false);
        let reasons: Vec<_> = (rows.iter())
            .map(|row| match &row.result {
                ElementResult::NotSent { error } => error.as_ref().map(|own| &*own.message),
                _ => panic!("nothing was sent"),
            })
            .collect();
        assert_eq!(reasons, [Some("why"), None]);
    }

    /// One look at an entry 1 of 3 filled, with `ours` resting: the size placed, and what was said.
    fn look(
        stops: &mut Stops,
        price: f64,
        (filled, held): (f64, f64),
        ours: Option<&str>,
        past: &[Past],
    ) -> (Option<(String, f64)>, String) {
        let mut store = Store::default();
        store.set_tickers(vec![crate::model::Ticker {
            symbol: "BTCUSDT".into(),
            mark: price,
            last: price,
            ..Default::default()
        }]);
        let mut cover = Cover::new(RULES, Purpose::Keep, vec![], vec![]);
        let guard = ours.map(|tag| Guard {
            id: "50".into(),
            tag: Some(tag.to_owned()),
            price: Some(80.),
            size: 1.,
            auto: false,
            from: None,
        });
        cover.judge(entry(), (filled, 3.), attached(), guard);
        // A known stop that no longer rests always has its end read first.
        let unexplained = !stops.0.is_empty() && !past.is_empty();
        assert!(!unexplained || cover.wants_history(stops, 0.) || repeats(stops, past));
        cover.history(past, Looked::past(0., false, std::iter::empty()), stops, 0.);
        let part = cover.judged.pop().unwrap();
        cover.measure(part, held, &store, 0.1, stops, 0.);
        // Each stop has an ID of its own.
        let count = stops.0["9"].sizes.len();
        let placed = match cover.next(&store, stops, 0., |_| Ok(format!("0x{count:0>32}"))) {
            Next::Place(stop) => Some((stop.client_order_id.unwrap(), stop.amount)),
            _ => None,
        };
        let said = cover.take_said().into_iter().map(|(_, text)| text);
        (placed, said.collect())
    }
    fn repeats(stops: &Stops, past: &[Past]) -> bool {
        let known = &stops.0["9"].ends;
        past.iter().all(|row| known.contains_key(&row.tag))
    }
    fn past(tag: &str, end: End) -> [Past; 1] {
        [Past {
            tag: tag.to_owned(),
            size: 1.,
            end: Some(end),
        }]
    }

    #[test]
    fn a_stop_that_fired_without_closing_is_placed_once_more_and_then_told() {
        let mut stops = Stops::default();
        let (first, _) = look(&mut stops, 99., (1., 1.), None, &[]);
        let (tag, size) = first.expect("the filled part gets its stop");
        assert_eq!(size, 1.);
        assert_eq!(look(&mut stops, 99., (1., 1.), Some(&tag), &[]).0, None);

        // It met the rest of the trader's own order: 0.4 closed, and the price is back above it.
        let vain = past(&tag, End::Fired { closed: Some(0.4) });
        let (again, said) = look(&mut stops, 81., (1., 0.6), None, &vain);
        let (second, size) = again.expect("the rest gets one again");
        assert!(
            (size - 0.6).abs() < 1e-9 && said.is_empty(),
            "{size} {said}"
        );

        let mut both = Vec::from(vain);
        both.extend(past(&second, End::Fired { closed: Some(0.) }));
        both[1].size = 0.6;
        let (third, said) = look(&mut stops, 81., (1., 0.6), None, &both);
        assert_eq!(third, None, "never a third");
        assert!(
            said.contains("0.6 of your BTCUSDT buy at 99 is still open"),
            "{said}"
        );
        assert_eq!(
            look(&mut stops, 81., (1., 0.6), None, &both),
            (None, String::new())
        );
    }

    #[test]
    fn past_its_price_or_seen_only_in_the_position_it_is_told_and_not_placed() {
        for (price, end) in [
            (79., End::Fired { closed: Some(0.) }),
            (99., End::Fired { closed: None }),
        ] {
            let mut stops = Stops::default();
            let (tag, _) = look(&mut stops, 99., (1., 1.), None, &[]).0.unwrap();
            let (placed, said) = look(&mut stops, price, (1., 1.), None, &past(&tag, end));
            assert_eq!(placed, None, "{end:?}");
            assert!(
                said.contains("is still open without a stop"),
                "{end:?} {said}"
            );
        }
    }

    #[test]
    fn a_stop_the_trader_cancelled_or_that_closed_its_part_is_never_put_back() {
        for (held, end) in [
            (1., End::Cancelled),
            (0., End::Fired { closed: Some(1.) }),
            (0., End::Fired { closed: None }),
        ] {
            let mut stops = Stops::default();
            let (tag, _) = look(&mut stops, 99., (1., 1.), None, &[]).0.unwrap();
            let seen = look(&mut stops, 99., (1., held), None, &past(&tag, end));
            assert_eq!(seen, (None, String::new()), "{end:?}");
        }
    }

    /// What a command at an entry 1 of 3 filled does when its reads were asked for at `at`: a stop's
    /// client ID, `unknown` or `done`.
    fn ask(
        stops: &mut Stops,
        purpose: Purpose,
        (list, history): (Option<Looked>, Looked),
        ours: Option<&str>,
        past: &[Past],
    ) -> String {
        let store = Store::default();
        let now = history.at;
        let mut cover = Cover::new(RULES, purpose, vec![], vec![]);
        let guard = ours.map(|tag| Guard {
            id: "50".into(),
            tag: Some(tag.to_owned()),
            price: Some(80.),
            size: 1.,
            auto: false,
            from: None,
        });
        cover.list = list;
        cover.judge(entry(), (1., 3.), attached(), guard);
        if cover.wants_history(stops, now) {
            cover.history(past, history, stops, now);
        }
        let part = cover.judged.pop().unwrap();
        cover.measure(part, 1., &store, 0.1, stops, now);
        let count = stops.0["9"].sizes.len();
        match cover.next(&store, stops, now, |_| {
            Ok(format!("0x{now:0>30}{count:0>2}"))
        }) {
            Next::Place(stop) => stop.client_order_id.unwrap(),
            Next::Held(error) => {
                assert!(error.message.contains("may still be open"), "{error:?}");
                "unknown".into()
            }
            Next::Done => "done".into(),
            _ => panic!("nothing else"),
        }
    }
    fn whole(at: f64) -> (Option<Looked>, Looked) {
        let past = Looked::past(at, false, std::iter::empty());
        (Looked::list(at, false), past)
    }
    /// A stop sent at 1000 whose answer was lost.
    fn lost() -> (Stops, String) {
        let mut stops = Stops::default();
        let tag = ask(&mut stops, Purpose::Keep, whole(1_000.), None, &[]);
        assert!(tag.starts_with("0x"));
        (stops, tag)
    }

    #[test]
    fn a_lost_stop_stays_unknown_until_two_looks_apart_miss_it_and_is_then_placed_again() {
        let (mut stops, tag) = lost();
        let mut keep = |at| ask(&mut stops, Purpose::Keep, whole(at), None, &[]);
        // Two commands in a row, and one just before the time is up.
        for at in [1_001., 1_002., 1_001. + LAND_MS - 1.] {
            assert_eq!(keep(at), "unknown", "{at}");
        }
        let second = keep(1_001. + LAND_MS);
        assert!(second.starts_with("0x") && second != tag, "{second}");
        assert_eq!(keep(1_002. + LAND_MS), "unknown", "the second one too");
    }

    #[test]
    fn a_lost_stop_that_shows_up_counts_from_then_on() {
        let (mut stops, tag) = lost();
        let mut keep =
            |at, ours, past: &[Past]| ask(&mut stops, Purpose::Keep, whole(at), ours, past);
        assert_eq!(keep(2_000., None, &[]), "unknown");
        assert_eq!(keep(90_000., Some(&tag), &[]), "done", "late in the list");
        // Once shown, its absence is an end that nothing explains, not a stop that never landed.
        assert_eq!(keep(900_000., None, &[]), "done");
        for end in [
            End::Cancelled,
            End::Fired {
                closed: Some(1.), // of 1
            },
        ] {
            let (mut stops, tag) = lost();
            let mut keep =
                |at, past: &[Past]| ask(&mut stops, Purpose::Keep, whole(at), None, past);
            assert_eq!(keep(2_000., &[]), "unknown");
            assert_eq!(keep(90_000., &past(&tag, end)), "done", "{end:?}");
            assert_eq!(keep(900_000., &[]), "done", "{end:?}");
        }
    }

    #[test]
    fn a_read_from_before_the_send_or_that_may_leave_a_stop_out_proves_nothing() {
        let past = |at| Looked::past(at, false, std::iter::empty());
        let full = |at, oldest: &[f64]| Looked::past(at, true, oldest.iter().copied());
        let sent = 1_000.;
        for (name, list, history) in [
            (
                "list as old as the send",
                Looked::list(sent, false),
                past(9e5),
            ),
            (
                "history as old as the send",
                Looked::list(9e5, false),
                past(sent),
            ),
            (
                "list that may be cut off",
                Looked::list(9e5, true),
                past(9e5),
            ),
            (
                "no history that far back",
                Looked::list(9e5, false),
                full(9e5, &[2_000., 3_000.]),
            ),
            (
                "undated history",
                Looked::list(9e5, false),
                full(9e5, &[-9e5, 0.]),
            ),
        ] {
            let (mut stops, _) = lost();
            for more in [0., 1e6] {
                let later = |mut looked: Looked| {
                    looked.at += if looked.at > sent { more } else { 0. };
                    looked
                };
                let reads = (list.map(later), later(history));
                let said = ask(&mut stops, Purpose::Keep, reads, None, &[]);
                assert_eq!(said, "unknown", "{name}");
            }
        }
        // A full one that goes back well past the send does.
        let (mut stops, _) = lost();
        let known = stops.0.get_mut("9").unwrap();
        known.unseen.values_mut().for_each(|own| own.sent = 5e5);
        for (at, placed) in [(9e5, false), (9e5 + LAND_MS, true)] {
            let reads = (Looked::list(at, false), full(at, &[8e5, 4e5]));
            let said = ask(&mut stops, Purpose::Keep, reads, None, &[]);
            assert_eq!(said != "unknown", placed, "{at}");
        }
    }

    #[test]
    fn a_cancel_and_an_edit_wait_for_a_lost_stop_too() {
        for purpose in [Purpose::Cancel, Purpose::Edit(80.)] {
            let (mut stops, _) = lost();
            let mut again = |at| ask(&mut stops, purpose, whole(at), None, &[]);
            assert_eq!(again(2_000.), "unknown");
            assert!(again(2_000. + LAND_MS).starts_with("0x"));
        }
    }

    /// ApeX, live 2026-12-30: the stop counts as filled, the trader's own rest fills by as much, and the
    /// position stays.
    #[test]
    fn a_stop_that_met_the_rest_of_its_own_order_is_replaced_only_while_the_price_is_ahead() {
        for (price, placed) in [(81., Some(1.)), (79., None)] {
            let mut stops = Stops::default();
            let (tag, _) = look(&mut stops, 99., (1., 1.), None, &[]).0.unwrap();
            let fired = past(&tag, End::Fired { closed: Some(1.) });
            let (stop, said) = look(&mut stops, price, (2., 1.), None, &fired);
            assert_eq!(stop.map(|(_, size)| size), placed, "at {price}");
            assert_eq!(
                said.contains("still open without a stop"),
                placed.is_none(),
                "{said}"
            );
        }
    }

    /// The same stop, seen to have met the rest of its own order `now` after the store last saw `stored`.
    /// Returns whether a price is asked for, whether the stop is placed again, and what was said.
    fn again(
        side: OrderSide,
        stored: Option<f64>,
        now: f64,
        read: Option<(Option<f64>, f64)>,
    ) -> (bool, bool, String) {
        let (mut stops, mut store) = (Stops::default(), Store::default());
        store.set_tickers(vec![crate::model::Ticker {
            symbol: "BTCUSDT".into(),
            mark: stored.unwrap_or_default(),
            last: stored.unwrap_or_default(),
            ..Default::default()
        }]);
        let tag = RULES.tied(format!("0x{:0>32}", ""), "9");
        let fired = past(&tag, End::Fired { closed: Some(1.) });
        let mut cover = Cover::new(RULES, Purpose::Keep, vec![], vec![]);
        let mut entry = entry();
        entry.side = side;
        cover.judge(entry, (2., 3.), attached(), []);
        assert_eq!(
            cover.wants_price(&stops, &store, now),
            None,
            "none has fired"
        );
        let looked = Looked::past(now, false, std::iter::empty());
        cover.history(&fired, looked, &mut stops, now);
        let wants = cover.wants_price(&stops, &store, now).is_some();
        if let Some((price, asked)) = read {
            cover.price(price, asked);
            assert_eq!(cover.wants_price(&stops, &store, now), None, "asked once");
        }
        let part = cover.judged.pop().unwrap();
        cover.measure(part, 1., &store, 0.1, &mut stops, now);
        let next = cover.next(&store, &mut stops, now, |_| Ok(format!("0x{:0>32}", "1")));
        let said = told(&mut cover);
        (wants, matches!(next, Next::Place(_)), said)
    }

    /// TEAL-1630: the stop is at 80, so a long's has been passed at 79 and a short's at 81.
    #[test]
    fn an_old_price_never_decides_whether_a_fired_stop_is_placed_again() {
        const OLD: f64 = FRESH_TICKER_MS + 1.;
        for (side, ahead, passed) in [(OrderSide::Buy, 81., 79.), (OrderSide::Sell, 79., 81.)] {
            for (name, stored, now, read, wants, placed) in [
                ("fresh", Some(ahead), FRESH_TICKER_MS, None, false, true),
                ("fresh", Some(passed), FRESH_TICKER_MS, None, false, false),
                ("only an old one", Some(ahead), OLD, None, true, false),
                ("unread", Some(ahead), OLD, Some((None, OLD)), true, false),
                (
                    "read",
                    Some(passed),
                    OLD,
                    Some((Some(ahead), OLD)),
                    true,
                    true,
                ),
                (
                    "read",
                    Some(ahead),
                    OLD,
                    Some((Some(passed), OLD)),
                    true,
                    false,
                ),
                ("none stored", None, 0., Some((Some(ahead), 0.)), true, true),
                (
                    "read too long ago",
                    None,
                    OLD,
                    Some((Some(ahead), 0.)),
                    true,
                    false,
                ),
                ("no price", None, 0., Some((Some(0.), 0.)), true, false),
                (
                    "no number",
                    None,
                    0.,
                    Some((Some(f64::NAN), 0.)),
                    true,
                    false,
                ),
            ] {
                let (asks, places, said) = again(side, stored, now, read);
                let case = format!("{side:?} {name} {stored:?} {read:?}: {said}");
                assert_eq!((asks, places), (wants, placed), "{case}");
                let is_told = said.contains("still open without a stop");
                assert_eq!(is_told, !placed, "{case}");
            }
        }
    }

    /// A long's stop sells into a fall, so it needs more at its trigger than a short's.
    #[test]
    fn a_stop_counts_from_the_real_minimum_and_a_cancel_places_from_the_last_resort() {
        const SIDED: Rules = Rules {
            least: |entry| match entry {
                OrderSide::Buy => 11.12,
                OrderSide::Sell => 10.1,
            },
            ..RULES
        };
        for (side, size, counts) in [
            (OrderSide::Buy, 0.138, false),
            (OrderSide::Buy, 0.139, true),
            (OrderSide::Sell, 0.126, false),
            (OrderSide::Sell, 0.127, true),
        ] {
            for purpose in [Purpose::Keep, Purpose::Cancel] {
                for is_shared in [true, false] {
                    let (store, mut stops) = (Store::default(), Stops::default());
                    let mut entry = entry();
                    entry.side = side;
                    let held = if is_shared { 2. } else { size };
                    let mut cover = Cover::new(SIDED, purpose, vec![], vec![]);
                    cover.judge(entry, (size, 3.), attached(), []);
                    let part = cover.judged.pop().unwrap();
                    cover.measure(part, held, &store, 0.001, &mut stops, 0.);
                    let placed = match cover.next(&store, &mut stops, 0., |_| Ok("id".into())) {
                        Next::Place(stop) => Some(stop.amount),
                        _ => None,
                    };
                    let places = counts || !is_shared || purpose == Purpose::Cancel;
                    assert_eq!(
                        placed,
                        places.then_some(size),
                        "{side:?} {size} {is_shared}"
                    );
                    // Another stop of this size covers the part only where it is sure to work.
                    let part = Part::new(super::tests::entry(), size, attached().unwrap());
                    let works = cover.works(size, part.stop, held, side);
                    assert_eq!(works, counts || !is_shared, "{side:?} {size} {is_shared}");
                }
            }
        }
    }

    /// A small whole position with its separate stop, whose entry then ended with 0.2 filled.
    fn grown() -> (Cover, Store, Stops, Box<PlaceOrderOpts>) {
        let (mut store, mut stops) = (Store::default(), Stops::default());
        let targets = vec![("9".to_owned(), None)];
        let mut cover = Cover::new(RULES, Purpose::Cancel, vec![], targets);
        cover.judge(entry(), (0.1, 3.), attached(), []);
        let part = cover.judged.pop().unwrap();
        cover.measure(part, 0.1, &store, 0.1, &mut stops, 0.);
        let placed = cover.next(&store, &mut stops, 0., |_| Ok("small".into()));
        assert!(matches!(placed, Next::Place(stop) if stop.amount == 0.1));
        store.upsert_order(listed("50", "small", 0.1));
        assert_eq!(cover.shown(&store, &mut stops).unwrap().id, "9");
        match cover.closed(0.2, 0.1, &mut stops, 0., |_| Ok("all".into())) {
            Closed::Place(stop) => (cover, store, stops, stop),
            _ => panic!("one stop for all of it"),
        }
    }
    fn listed(id: &str, client: &str, size: f64) -> Order {
        let mut stop = entry();
        stop.id = id.into();
        stop.client_order_id = Some(client.into());
        stop.kind = OrderType::StopLoss;
        stop.side = OrderSide::Sell;
        stop.amount = size;
        stop.status = OrderStatus::Open;
        stop
    }
    fn told(cover: &mut Cover) -> String {
        let said = cover.take_said().into_iter().map(|(_, text)| text);
        said.collect()
    }

    #[test]
    fn a_late_fill_moves_to_one_stop_for_all_of_it_before_the_smaller_one_goes() {
        let (mut cover, mut store, mut stops, stop) = grown();
        assert_eq!((stop.amount, stop.price), (0.2, Some(80.)));
        let known = &stops.0["9"];
        let given = known.sizes.values().sum::<f64>() - known.replaced;
        assert!((given - 0.2).abs() < 1e-9, "counted once: {given}");
        assert!(
            cover.placing() && told(&mut cover).is_empty(),
            "not listed yet"
        );
        store.upsert_order(listed("51", "all", 0.2));
        assert_eq!(
            cover.shown(&store, &mut stops).unwrap().id,
            "50",
            "only now the smaller one"
        );
        let said = told(&mut cover);
        assert!(
            said.contains("0.2 filled. A separate stop at 80 covers the filled part"),
            "{said}"
        );
        assert!(matches!(
            cover.next(&store, &mut stops, 0., |_| panic!()),
            Next::Done
        ));
    }

    #[test]
    fn a_stop_for_all_of_it_that_fails_is_told_and_the_smaller_one_stays() {
        let (mut cover, store, mut stops, _) = grown();
        let refused = VenueError::new("No").outcome(Outcome::Rejected);
        let definite = Proof {
            definite: true,
            too_small: true,
            ..Proof::default()
        };
        assert!(matches!(
            cover.failed(refused, definite, Some(&store), &mut stops),
            Failed::GoOn
        ));
        let said = told(&mut cover);
        assert!(
            said.contains("A stop for all of it was refused by Hyperliquid"),
            "{said}"
        );
        assert!(said.contains("is for 0.1 only"), "{said}");
        assert!(
            matches!(cover.next(&store, &mut stops, 0., |_| panic!()), Next::Done),
            "nothing more is sent"
        );

        let (mut cover, store, mut stops, _) = grown();
        let lost = VenueError::new("?").outcome(Outcome::Unknown);
        let Failed::End(error) = cover.failed(lost, Proof::default(), Some(&store), &mut stops)
        else {
            panic!("an unknown one ends the command");
        };
        let never_listed = grown().0.unconfirmed();
        for error in [error, never_listed] {
            assert_eq!(error.outcome, Some(Outcome::Unknown));
            assert!(
                error.message.contains("was not confirmed"),
                "{}",
                error.message
            );
            assert!(!error.message.contains(CANCEL_HELD), "{}", error.message);
        }
    }

    #[test]
    fn a_proven_refused_cancel_says_the_order_is_open_and_keeps_its_separate_stop() {
        let (mut store, mut stops) = (Store::default(), Stops::default());
        let mut cover = Cover::new(RULES, Purpose::Cancel, vec![], vec![("9".to_owned(), None)]);
        cover.judge(entry(), (1., 3.), attached(), []);
        let part = cover.judged.pop().unwrap();
        cover.measure(part, 1., &store, 0.1, &mut stops, 0.);
        cover.next(&store, &mut stops, 0., |_| Ok("id".into()));
        store.upsert_order(listed("50", "id", 1.));
        cover.shown(&store, &mut stops);
        let refused = VenueError::new("No permission").outcome(Outcome::Rejected);
        let definite = Proof {
            definite: true,
            ..Proof::default()
        };
        assert!(matches!(
            cover.failed(refused, definite, Some(&store), &mut stops),
            Failed::GoOn
        ));
        let Next::Held(error) = cover.next(&store, &mut stops, 0., |_| panic!("no second stop"))
        else {
            panic!("the command says why");
        };
        assert_eq!(error.outcome, Some(Outcome::Rejected));
        let text = "was not cancelled, so it is still open. A separate stop at 80 covers the 1 that had filled and stays. No permission";
        assert!(error.message.contains(text), "{}", error.message);
        assert!(!error.message.contains(CANCEL_HELD));
    }

    /// Live 2026-12-31: 0.033 with 0.015 left, and a separate stop for exactly 0.018.
    #[test]
    fn a_stop_for_exactly_what_filled_is_enough_whatever_the_subtraction_leaves() {
        let mut store = Store::default();
        store.set_positions(vec![crate::model::Position {
            symbol: "BTCUSDT".into(),
            side: PositionSide::Long,
            contracts: 0.018,
            id: "p".into(),
            entry_price: 99.,
            notional: 0.,
            leverage: 1.,
            margin_type: None,
            position_mode: None,
            unrealized_pnl: 0.,
            realized_pnl: None,
            liquidation_price: 0.,
            margin_size: None,
            last_update: None,
        }]);
        let cut = |store: &Store| {
            bare_after_cut(
                store,
                "9",
                "BTCUSDT",
                OrderSide::Buy,
                (0.033 - 0.015, 0.033),
            )
        };
        let told = cut(&store).expect("nothing covers it yet");
        assert!(told.contains("after 0.018 of 0.033 filled"), "{told}");
        let mut stop = entry();
        stop.id = "50".into();
        stop.kind = OrderType::StopLoss;
        stop.side = OrderSide::Sell;
        stop.amount = 0.018;
        stop.status = OrderStatus::Open;
        store.upsert_order(stop);
        assert_eq!(cut(&store), None);
    }
}
