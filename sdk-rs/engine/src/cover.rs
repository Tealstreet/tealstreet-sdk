//! Cancelling a partly filled entry whose attached stop works only once the entry has filled whole
//! and goes with it (TEAL-1267, TEAL-1292). The filled part first gets a separate stop at the same
//! price, and the entry is cancelled only once a list shows that stop. The same stop is placed
//! while the entry still rests (`Keep`) and before an edit that re-places it (`Edit`). This holds
//! every decision and word; a venue brings its own reads, writes and waits.
use crate::error::{CANCEL_HELD, ErrorKind, Outcome, VenueError};
use crate::log::Level;
use crate::model::{Order, OrderSide, OrderStatus, OrderType, PlaceOrderOpts, PositionSide};
use crate::stop_move::names;
use crate::{Store, num};
use std::collections::{HashMap, HashSet, VecDeque};

/// Ends the text of an entry never reached: trying again protects its filled part.
pub const NOT_REACHED: &str =
    "was not cancelled, because cancelling the other orders failed. Try it again.";

/// How long one read of the venue's history answers for an entry's separate stops.
const HISTORY_MS: f64 = 60_000.0;
/// How many entries [`Stops`] remembers.
const KNOWN_KEPT: usize = 1024;

/// What a venue's stops are like.
#[derive(Clone, Copy)]
pub struct Rules {
    pub venue: &'static str,
    /// The venue rejects a stop worth less when it fires, unless it closes the whole position.
    /// 0 where any size works.
    pub least: f64,
    /// How many characters of a client ID are its namespace. The entry's mark follows them.
    pub keep: usize,
}
impl Rules {
    /// Whether a client ID is that of a separate stop for this entry.
    pub fn marks(&self, tag: Option<&str>, entry: &str) -> bool {
        tag.and_then(|tag| tag.get(self.keep..))
            .is_some_and(|rest| rest.starts_with(&mark(entry)))
    }
    /// Ties a new client ID to the entry, with the lots of the smaller stops it replaced: any
    /// client can then tell from the venue's own rows what the filled part was given.
    fn tie(&self, mut id: String, entry: &str, replaced: u32) -> String {
        let mut text = mark(entry);
        if self.least > 0. {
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
            .filter(|_| self.least > 0.)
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
#[derive(Default)]
struct Known {
    /// Sizes by client ID.
    sizes: HashMap<String, f64>,
    /// What the smaller stops held that a larger one replaced.
    replaced: f64,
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
    fn forget(&mut self, part: &Part) {
        if let Some(id) = &part.placed {
            self.of(&part.entry.id).sizes.remove(id);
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
    /// Smaller separate stops are being cancelled for one large enough to work.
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
    /// Separate stops to cancel before the next write, by ID.
    leaving: Vec<String>,
    /// All that such stops held, and the same in lots.
    replaced: (f64, u32),
    pub size: f64,
    /// The separate stop's client ID, once it is sent.
    pub placed: Option<String>,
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
            size: 0.,
            placed: None,
        }
    }
    fn side(&self) -> OrderSide {
        self.entry.side.opposite()
    }
    fn named(&self) -> String {
        entry_text(&self.entry)
    }
    /// The separate stop as the store lists it.
    pub fn listed<'a>(&self, store: &'a Store) -> Option<&'a Order> {
        let placed = self.placed.as_ref()?;
        store.orders().iter().find(|order| {
            names(
                std::slice::from_ref(placed),
                &order.id,
                order.client_order_id.as_deref(),
            ) && order.id != *placed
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
    /// Every entry is dealt with, and some were kept.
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

#[derive(Clone)]
pub struct Cover {
    rules: Rules,
    purpose: Purpose,
    pub stage: Stage,
    /// Entries not judged yet.
    pub entries: Vec<Order>,
    /// Every order this command names: a stop it cancels itself is not replaced.
    named: HashSet<String>,
    /// Entries whose position is still to be read.
    pub judged: Vec<Part>,
    /// Entries that need no stop of their own.
    plain: Vec<Order>,
    parts: VecDeque<Part>,
    /// An entry that filled whole, with the separate stops its own now replaces.
    whole: Option<Part>,
    pub now: Option<Part>,
    /// Orders left open, in the words the user reads.
    kept: Vec<String>,
    /// Orders this command did cancel, named beside a held one.
    cancelled: Vec<String>,
    said: Vec<(Level, String)>,
    /// The command's ending is told in full.
    over: bool,
}

fn entry_text(order: &Order) -> String {
    let side = match order.side {
        OrderSide::Buy => "buy",
        OrderSide::Sell => "sell",
    };
    format!("{} {side} at {}", order.symbol, order.price)
}
/// Contracts the store shows on the side `side` opens.
fn stored_position(store: &Store, symbol: &str, side: OrderSide) -> f64 {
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
    pub fn new(
        rules: Rules,
        purpose: Purpose,
        entries: Vec<Order>,
        named: HashSet<String>,
    ) -> Self {
        Self {
            rules,
            purpose,
            stage: Stage::Judging,
            entries,
            named,
            judged: Vec::new(),
            plain: Vec::new(),
            parts: VecDeque::new(),
            whole: None,
            now: None,
            kept: Vec::new(),
            cancelled: Vec::new(),
            said: Vec::new(),
            over: false,
        }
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
        self.kept.push(match self.purpose {
            Purpose::Cancel => format!(
                "Your {entry} was not cancelled. {filled} of it has filled, and {reason}: {CANCEL_HELD}"
            ),
            Purpose::Edit(_) => format!(
                "Your stop was not changed. {filled} of your {entry} has filled, and {reason}."
            ),
            Purpose::Keep => format!("{filled} of your {entry} has filled, and {reason}."),
        });
    }
    fn keep_unread(&mut self, order: &Order) {
        let (entry, venue) = (entry_text(order), self.rules.venue);
        self.kept.push(match self.purpose {
            Purpose::Cancel => format!(
                "Your {entry} was not cancelled, because {venue} did not say how much of it has filled: {CANCEL_HELD}"
            ),
            Purpose::Edit(_) => format!(
                "Your stop was not changed, because {venue} did not say how much of your {entry} has filled."
            ),
            Purpose::Keep => format!(
                "{venue} did not say how much of your {entry} has filled, so no stop was added for that part."
            ),
        });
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
        format!("{went}{}", self.kept.join(" "))
    }
    /// The entries never reached, after an end no write may follow.
    fn keep_rest(&mut self) {
        for order in self.entries.drain(..).chain(self.plain.drain(..)) {
            self.kept
                .push(format!("Your {} {NOT_REACHED}", entry_text(&order)));
        }
        let unmeasured = std::mem::take(&mut self.judged);
        for part in unmeasured
            .into_iter()
            .chain(std::mem::take(&mut self.parts))
        {
            self.keep(&part, "a separate stop for that part was not tried");
        }
    }
    fn kept_error(&mut self) -> VenueError {
        self.over = true;
        let mut error = VenueError::new(self.told())
            .kind(ErrorKind::Rejected)
            .outcome(Outcome::Rejected);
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
            let price = guard.price.unwrap_or(part.stop);
            // Auto stop loss keeps its whole stop itself, wherever it stands.
            if guard.size == 0. && (near || (auto && guard.auto)) {
                self.plain.push(part.entry);
                return;
            }
            if near {
                part.guards.push((guard.size, price));
            }
            if let Some(tag) = guard
                .tag
                .filter(|tag| self.rules.marks(Some(tag), &part.entry.id))
            {
                part.ours.push((guard.id, tag, guard.size, price));
            }
        }
        self.judged.push(part);
    }
    /// The entry has filled whole. Once its own stop is listed, the separate ones go.
    pub fn filled_whole(&mut self, entry: Order, guards: &[Guard], stops: &mut Stops) {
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
        }
    }
    /// Whether the venue's history is still to be asked for separate stops that have ended.
    pub fn wants_history(&self, stops: &Stops, now: f64) -> bool {
        self.keeps()
            && self.judged.iter().any(|part| {
                let known = stops.0.get(&part.entry.id);
                known
                    .and_then(|known| known.read_at)
                    .is_none_or(|at| now - at > HISTORY_MS)
            })
    }
    /// The venue's past stops, by client ID and size.
    pub fn history(&self, rows: &[(String, f64)], stops: &mut Stops, now: f64) {
        for part in &self.judged {
            let known = stops.of(&part.entry.id);
            known.read_at = Some(now);
            for (tag, size) in rows {
                if self.rules.marks(Some(tag), &part.entry.id) {
                    known.sizes.entry(tag.clone()).or_insert(*size);
                }
            }
        }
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
    ) {
        let held = read.max(stored_position(store, &part.entry.symbol, part.entry.side));
        let known = stops.of(&part.entry.id);
        known.own.clone_from(&part.stop_id);
        for (_, tag, size, _) in &part.ours {
            known.sizes.insert(tag.clone(), *size);
        }
        for tag in known.sizes.keys() {
            known.replaced = known
                .replaced
                .max(f64::from(self.rules.replaced(tag)) * step);
        }
        let given = known.sizes.values().sum::<f64>() - known.replaced;
        let standing: f64 = part
            .guards
            .iter()
            .filter(|(size, price)| self.works(*size, *price, held))
            .map(|(size, _)| size)
            .sum();
        let room = held - standing;
        part.size = lot_floor((part.filled - given).min(room).max(0.), step);
        // Ours that no longer work beside a larger position, where the trader left them.
        let mut small = 0.;
        let mut leaving = Vec::new();
        for (id, _, size, price) in &part.ours {
            if *price == part.stop && !self.works(*size, *price, held) {
                small += size;
                leaving.push(id.clone());
            }
        }
        if part.size > 0. && small > 0. {
            let whole = lot_floor((part.size + small).min(room), step);
            if self.works(whole, part.stop, held) {
                part.size = whole;
                part.leaving = leaving;
                let replaced = known.replaced + small;
                part.replaced = (replaced, (replaced / step).round() as u32);
            }
        }
        if part.replaced.1 == 0 && step > 0. {
            part.replaced = (known.replaced, (known.replaced / step).round() as u32);
        }
        let moves = matches!(self.purpose, Purpose::Edit(_)) && !part.ours.is_empty();
        if moves || (part.size > 0. && self.works(part.size, part.stop, held)) {
            self.parts.push_back(part);
        } else {
            if part.size + small > 0. && (self.cancels() || !known.told_small) {
                known.told_small = true;
                part.size += small;
                self.warn(self.too_small(&part));
            }
            self.plain.push(part.entry);
        }
    }
    /// Whether a listed stop this size would really close when it fires.
    fn works(&self, size: f64, price: f64, held: f64) -> bool {
        size * price >= self.rules.least || size >= held * (1. - 1e-9)
    }
    fn too_small(&self, part: &Part) -> String {
        let (entry, size, venue) = (part.named(), part.size, self.rules.venue);
        match self.purpose {
            Purpose::Cancel => format!(
                "Cancelling your {entry}. The {size} that filled is too small for a stop on {venue}, so it has no stop."
            ),
            _ => format!(
                "{size} of your {entry} has filled. That is too small for a stop on {venue}, so it has none until more fills."
            ),
        }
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
        stops: &mut Stops,
        mut mint: impl FnMut(Option<&str>) -> Result<String, String>,
    ) -> Next {
        let now = self.now.take();
        // The smaller stops are gone, so the one that replaces them comes next.
        if let Some(part) = now.filter(|_| matches!(self.stage, Stage::Retiring | Stage::Moving)) {
            stops.of(&part.entry.id).replaced = part.replaced.0;
            self.parts.push_front(part);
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
            if !part.leaving.is_empty() {
                let leaving = std::mem::take(&mut part.leaving);
                self.now = Some(part);
                self.stage = Stage::Retiring;
                return Next::Drop(leaving);
            }
            match mint(part.tag.as_deref()) {
                Ok(id) => {
                    let id = self.rules.tie(id, &part.entry.id, part.replaced.1);
                    part.placed = Some(id.clone());
                    let known = stops.of(&part.entry.id);
                    known.sizes.insert(id.clone(), part.size);
                    let stop = separate_stop(&part, part.size, id);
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
        if self.kept.is_empty() {
            Next::Done
        } else {
            Next::Held(self.kept_error())
        }
    }
    /// A list shows the separate stop: its entry, if that is to be cancelled now.
    pub fn shown(&mut self, store: &Store) -> Option<Order> {
        if !self.cancels() {
            self.now = None;
            self.stage = Stage::Next;
            return None;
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
    /// The ended entry's own total.
    pub fn closed(
        &mut self,
        total: f64,
        step: f64,
        stops: &mut Stops,
        mint: impl FnOnce(Option<&str>) -> Result<String, String>,
    ) -> Closed {
        let Rules { venue, least, .. } = self.rules;
        let Some(part) = self.now.as_mut() else {
            return Closed::Next;
        };
        // Filled whole: its own stop works now, so the separate one goes once that shows.
        if total >= part.entry.amount * (1. - 1e-9) {
            return Closed::Whole;
        }
        self.stage = Stage::Next;
        let mut next = Closed::Next;
        let missed = lot_floor((total - part.filled).max(0.), step);
        // Beside what already filled, neither closes the whole position by itself any more.
        if missed > 0. && part.size.min(missed) * part.stop < least {
            self.said
                .push((Level::Warn, late_fill_small(part, missed, venue)));
            return Closed::Next;
        }
        if missed > 0. {
            match mint(part.tag.as_deref()) {
                Ok(id) => {
                    let id = self.rules.tie(id, &part.entry.id, part.replaced.1);
                    let known = stops.of(&part.entry.id);
                    known.sizes.insert(id.clone(), missed);
                    part.placed = Some(id.clone());
                    next = Closed::Place(separate_stop(part, missed, id));
                    part.size = missed;
                    self.stage = Stage::Topping;
                }
                Err(_) => self.said.push((Level::Warn, late_fill_bare(part, missed))),
            }
        }
        let mut text = format!(
            "Your {} was cancelled after {total} filled. A separate stop at {} covers the filled part.",
            part.named(),
            part.stop
        );
        if part.take_profit {
            text.push_str(
                " Its take profit was cancelled with the order, so add one if you still want it.",
            );
        }
        self.said.push((Level::Info, text));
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
    pub fn end_unread(&mut self, whole: bool) {
        let Some(part) = self.now.take() else {
            return;
        };
        self.stage = Stage::Next;
        self.warn(if whole {
            self.both_stops(&part)
        } else {
            format!(
                "Your {} was cancelled. A separate stop at {} covers the {} that had filled, but {} did not confirm whether more filled. Check your position and its stop.",
                part.named(),
                part.stop,
                part.filled,
                self.rules.venue
            )
        });
    }
    /// Nobody can say whether the separate stop rests, so it counts as missing and is not sent
    /// again.
    pub fn unconfirmed(&mut self) -> VenueError {
        if let Some(part) = self.now.take() {
            let reason = format!(
                "a separate stop at {} for that part wasn’t confirmed, so it may still be open. Check your open orders",
                part.stop
            );
            self.keep(&part, &reason);
        }
        self.keep_rest();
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
        match self.stage {
            // The orders that needed no stop failed: the rest are still judged and told.
            Stage::Judging | Stage::Next | Stage::Moving | Stage::Clearing | Stage::Closing => {
                if self.stage == Stage::Moving {
                    self.parts.extend(self.now.take());
                }
                if let Some(part) = self.now.take() {
                    error.message = format!(
                        "Cancelling your {} wasn’t confirmed, so it may still be open. A separate stop at {} covers the {} that had filled. {words}",
                        part.named(),
                        part.stop,
                        part.filled
                    );
                    error.outcome = Some(Outcome::Unknown);
                    error.presents = true;
                }
                self.keep_rest();
                if !self.kept.is_empty() {
                    // Kept text replaces the engine's own, so it says the unconfirmed part itself.
                    if !error.presents {
                        error.message =
                            if proof.unconfirmed || error.outcome == Some(Outcome::Unknown) {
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
            Stage::Retiring => {
                if let Some(part) = self.now.take() {
                    let reason = format!("its smaller stop could not be replaced ({words})");
                    self.keep(&part, &reason);
                }
                if proof.definite {
                    self.stage = Stage::Next;
                    return Failed::GoOn;
                }
                self.keep_rest();
                let mut told = self.kept_error();
                told.kind = error.kind;
                told.outcome = Some(Outcome::Unknown);
                Failed::End(told)
            }
            Stage::Placing if proof.definite => {
                let Some(part) = self.now.take() else {
                    return Failed::End(error);
                };
                stops.forget(&part);
                self.stage = Stage::Next;
                if proof.too_small && self.cancels() {
                    self.warn(self.too_small(&part));
                    let live = store.and_then(|store| store.order(&part.entry.id));
                    return Failed::Cancel(Box::new(live.unwrap_or(&part.entry).to_owned()));
                }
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
            Stage::Placing => {
                let mut told = self.unconfirmed();
                told.kind = error.kind;
                Failed::End(told)
            }
            Stage::Topping => {
                if let Some(part) = self.now.take() {
                    let late = late_fill_bare(&part, part.size);
                    if proof.definite {
                        stops.forget(&part);
                        self.warn(late);
                        self.stage = Stage::Next;
                        return Failed::GoOn;
                    }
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
                }
                self.end_with_kept(error)
            }
        }
    }
    fn both_stops(&self, part: &Part) -> String {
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
    fn end_with_kept(&mut self, mut error: VenueError) -> Failed {
        self.over = true;
        self.keep_rest();
        if !self.kept.is_empty() {
            error.message = format!("{} {}", error.message, self.told());
            error.presents = true;
        }
        Failed::End(error)
    }
}

fn late_fill_bare(part: &Part, size: f64) -> String {
    format!(
        "Your {} filled {size} more while it was being cancelled, and a stop for that part was not confirmed. Check your position and its stop.",
        part.named()
    )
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
    (stored_position(store, symbol, side) > 0. && covered < filled).then(|| {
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
        attached_stop_scope: None,
        replaces_order_id: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULES: Rules = Rules {
        venue: "Hyperliquid",
        least: 11.,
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
            let mut cover = Cover::new(RULES, Purpose::Cancel, vec![], HashSet::new());
            cover.judge(entry(), (0.1, 3.), attached(), []);
            let part = cover.judged.pop().unwrap();
            cover.measure(part, held, &store, 0.1, &mut stops);
            let size = match cover.next(&mut stops, |_| Ok("id".into())) {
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
}
