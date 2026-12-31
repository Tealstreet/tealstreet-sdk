//! Cancelling a partly filled entry whose attached stop works only once the entry has filled whole
//! and goes with it (TEAL-1267, TEAL-1292). The filled part first gets a separate stop at the same
//! price, and the entry is cancelled only once a list shows that stop. This holds every decision
//! and word; a venue brings its own reads, writes and waits.
use crate::error::{
    CANCEL_HELD, ErrorCause, ErrorKind, Outcome, VenueError, already_filled, closed_unconfirmed,
};
use crate::log::Level;
use crate::model::{
    AttachedStopScope, Order, OrderSide, OrderStatus, OrderType, PlaceOrderOpts, PositionSide,
};
use crate::stop_move::names;
use crate::write_plan::{Element, ElementOutcome, ElementResult};
use crate::{Store, num};
use std::collections::{HashMap, HashSet, VecDeque};

/// Starts the text of an entry's own unconfirmed cancel, which also says what its filled part has.
pub const CANCEL_UNCONFIRMED: &str = "Cancelling your ";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Stage {
    /// Reading what each entry has filled.
    Judging,
    /// Between entries.
    Next,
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
    pub size: f64,
    /// The position it belongs to, as last read.
    held: f64,
    /// The separate stop's client ID, once it is sent. `None` after that when the part was too
    /// small for one.
    pub placed: Option<String>,
    /// The venue called it already gone when its cancel arrived (TEAL-1262).
    gone: bool,
    /// The separate stop that one for all of it is replacing: its client ID and size.
    smaller: Option<(String, f64)>,
}
impl Part {
    fn side(&self) -> OrderSide {
        self.entry.side.opposite()
    }
    fn named(&self) -> String {
        entry_text(&self.entry)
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
    pub price: Option<f64>,
    pub size: f64,
    pub auto: bool,
}

/// What the venue does next.
pub enum Next {
    /// Every entry is dealt with.
    Done,
    Place(Box<PlaceOrderOpts>),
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
    venue: &'static str,
    /// The venue rejects a stop worth less when it fires, unless it closes the whole position.
    least: f64,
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
    /// `least`: the smallest stop value that works at this venue, 0 where any size does. `targets`:
    /// every order the command names, with its client ID.
    pub fn new(
        venue: &'static str,
        least: f64,
        entries: Vec<Order>,
        targets: Vec<(String, Option<String>)>,
    ) -> Self {
        let named = targets.iter().map(|(id, _)| id.clone()).collect();
        Self {
            venue,
            least,
            stage: Stage::Judging,
            entries,
            named,
            targets,
            successors: Vec::new(),
            judged: Vec::new(),
            plain: Vec::new(),
            parts: VecDeque::new(),
            now: None,
            kept: Vec::new(),
            ended_first: Vec::new(),
            unproven: None,
            begun: HashSet::new(),
            ended_by: String::new(),
            cancelled: Vec::new(),
            said: Vec::new(),
            over: false,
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
        let part = self.judged.iter().chain(&self.parts).chain(&self.now);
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
        self.hold(&part.entry, held(part, reason));
    }
    fn hold(&mut self, order: &Order, text: String) {
        let id = self.named_id(&order.id);
        self.kept.push(Kept { id, text });
    }
    fn keep_unread(&mut self, order: &Order) {
        let text = format!(
            "Your {} was not cancelled, because {} did not say how much of it has filled: {CANCEL_HELD}",
            entry_text(order),
            self.venue
        );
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
            Stage::Dropping => both_stops(part),
            _ => format!(
                "A separate stop at {} may still be open. Check your open orders.",
                part.stop
            ),
        }
    }
    /// The write out now cancels the entry, or takes the separate stop back.
    pub fn ends_entry(&self) -> bool {
        matches!(self.stage, Stage::Clearing | Stage::Dropping)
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
        if self.stage != Stage::Dropping {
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
        let Some(stop) = stop.filter(|stop| filled > size * 1e-9 && !self.names(&stop.id)) else {
            self.plain.push(entry);
            return;
        };
        let mut standing = Vec::new();
        for guard in guards {
            let near = guard.price.is_some_and(|px| match entry.side {
                OrderSide::Buy => px >= stop.price,
                OrderSide::Sell => px <= stop.price,
            });
            // Auto stop loss keeps its whole stop itself, wherever it stands.
            if guard.size == 0. && (near || (stop.auto && guard.auto)) {
                self.plain.push(entry);
                return;
            } else if near {
                standing.push((guard.size, guard.price.unwrap_or(stop.price)));
            }
        }
        self.judged.push(Part {
            stop_id: stop.id,
            stop: stop.price,
            tag: stop.tag,
            take_profit: stop.take_profit,
            entry,
            filled,
            guards: standing,
            size: 0.,
            held: 0.,
            placed: None,
            gone: false,
            smaller: None,
        });
    }
    /// How much of a judged part is still held, so no stop is larger than what it protects.
    /// Either view may trail the fill: a position one of them shows is one to protect.
    pub fn measure(&mut self, mut part: Part, read: f64, store: &Store, step: f64) {
        let held = read.max(stored_position(store, &part.entry.symbol, part.entry.side));
        let standing: f64 = part
            .guards
            .iter()
            .filter(|(size, price)| self.works(*size, *price, held))
            .map(|(size, _)| size)
            .sum();
        part.size = lot_floor(part.filled.min(held - standing).max(0.), step);
        part.held = held;
        if part.size > 0. {
            self.parts.push_back(part);
        } else {
            self.plain.push(part.entry);
        }
    }
    /// Whether a listed stop this size would really close when it fires.
    fn works(&self, size: f64, price: f64, held: f64) -> bool {
        size * price >= self.least * (1. - 1e-9) || size >= held * (1. - 1e-9)
    }
    /// The entry goes without a separate stop, as [`Next::Clear`] says.
    fn clear_bare(&mut self, store: Option<&Store>, mut part: Part) -> Box<Order> {
        part.placed = None;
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
        std::mem::take(&mut self.plain)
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
        mut mint: impl FnMut(Option<&str>) -> Result<String, String>,
    ) -> Next {
        if let Some(part) = self.now.take()
            && self.stage == Stage::Topping
            && part.placed.is_none()
        {
            let text = cancelled_text(&part, &covered(&part));
            self.said.push((Level::Info, text));
        }
        self.stage = Stage::Next;
        while let Some(mut part) = self.parts.pop_front() {
            if !self.works(part.size, part.stop, part.held) {
                return Next::Clear(self.clear_bare(Some(store), part));
            }
            match mint(part.tag.as_deref()) {
                Ok(id) => {
                    part.placed = Some(id.clone());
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
    /// A list shows the separate stop: what to cancel now, its entry or the smaller stop it replaces.
    pub fn shown(&mut self, store: &Store) -> Option<Order> {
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
        mint: impl FnOnce(Option<&str>) -> Result<String, String>,
    ) -> Closed {
        let Some(mut part) = self.now.take() else {
            return Closed::Next;
        };
        let bare = part.placed.is_none();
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
        let small = !self.works(missed, part.stop, part.held + late);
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
                    self.venue
                ),
            ));
            return Closed::Next;
        }
        // The separate stop worked only as the whole position, which it no longer is. One for all of
        // it goes first; the small one follows once that is listed.
        if late > 0. && !bare && !self.works(part.size, part.stop, part.held + late) {
            let all = lot_floor(part.size + late, step);
            if !self.works(all, part.stop, part.held + late) {
                self.warn(late_fill_small(&part, late, self.venue));
                return Closed::Next;
            }
            part.filled = lot_floor(total, step);
            part.held += late;
            part.smaller = part.placed.take().map(|id| (id, part.size));
            part.size = all;
            let Ok(id) = mint(part.tag.as_deref()) else {
                self.warn(late_fill_bare(&part, all, NOT_SENT));
                return Closed::Next;
            };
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
                self.venue
            ));
        } else if missed > 0. {
            match mint(part.tag.as_deref()) {
                Ok(id) => {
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
            if let Some(text) = self.now.as_ref().map(both_stops) {
                self.warn(text);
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
            both_stops(&part)
        } else {
            format!(
                "Your {} {}. {}, but {} did not confirm whether more filled. Check your position and its stop.",
                part.named(),
                part.how_it_ended(),
                self.so_far(&part),
                self.venue
            )
        });
        if !whole && part.gone {
            self.ended_first.push(Ended {
                error: closed_unconfirmed(&part.entry.symbol, said, false),
                id: Some(self.named_id(&part.entry.id)),
            });
        }
    }
    /// What stands behind the part that had filled when the entry's cancel was sent.
    fn so_far(&self, part: &Part) -> String {
        if part.placed.is_some() {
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
            self.venue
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
        match self.clone().failed(lost, Proof::default(), None) {
            Failed::End(error) => error.presents.then_some(error.message),
            _ => None,
        }
    }

    /// A failed write inside a cancel.
    pub fn failed(&mut self, mut error: VenueError, proof: Proof, store: Option<&Store>) -> Failed {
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
                    let stays = if part.placed.is_none() {
                        ""
                    } else {
                        " and stays"
                    };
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
            Stage::Judging | Stage::Next | Stage::Clearing | Stage::Closing => {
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
            Stage::Placing if proof.definite => {
                let Some(part) = self.now.take() else {
                    return Failed::End(error);
                };
                if proof.too_small {
                    return Failed::Cancel(self.clear_bare(store, part));
                }
                self.stage = Stage::Next;
                let reason = if error.outcome == Some(Outcome::NotSent) {
                    format!("a separate stop for that part could not be sent ({words})")
                } else {
                    format!(
                        "{} refused a separate stop for that part ({words})",
                        self.venue
                    )
                };
                self.keep(&part, &reason);
                Failed::GoOn
            }
            // Its time ran out before it was sent, so no stop rests.
            Stage::Placing if error.outcome == Some(Outcome::NotSent) => {
                if let Some(part) = self.now.take() {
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
                        _ if proof.definite => format!("was refused by {}", self.venue),
                        _ => "was not confirmed".into(),
                    };
                    let late = late_fill_bare(&part, part.size, &why);
                    if proof.definite {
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
                    self.warn(both_stops(&part));
                    if proof.definite {
                        self.stage = Stage::Next;
                        return Failed::GoOn;
                    }
                    self.unproven = Some(both_stops(&part));
                }
                self.end_with_kept(error)
            }
        }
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

fn both_stops(part: &Part) -> String {
    if part.smaller.is_some() {
        return format!(
            "A separate stop at {} covers what filled of your {}. The smaller one before it may still be open too. Check your open orders.",
            part.stop,
            part.named()
        );
    }
    format!(
        "Your {} filled completely before it could be cancelled, so its own stop is working. The separate stop at {} may still be open too. Check your open orders.",
        part.named(),
        part.stop
    )
}
const NOT_SENT: &str = "could not be sent";
fn late_fill_bare(part: &Part, size: f64, why: &str) -> String {
    if let Some((_, smaller)) = &part.smaller {
        let none = format!(
            "A stop for all of it {why}. The one before it is for {smaller} only, too small beside the rest. Check your position and its stop."
        );
        return cancelled_text(part, &none);
    }
    if part.placed.is_none() {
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
            let mut cover = Cover::new("Hyperliquid", 10., vec![], vec![]);
            cover.judge(entry(), (0.1, 3.), attached(), []);
            let part = cover.judged.pop().unwrap();
            cover.measure(part, held, &store, 0.1);
            let size = match cover.next(&store, |_| Ok("id".into())) {
                Next::Place(stop) => Some(stop.amount),
                _ => None,
            };
            assert_eq!(size, placed, "{held} held");
        }
    }

    /// No cancel of it was even begun, and its separate stop may rest: without a reason of its
    /// own the engine would try the entry again and could place a second stop.
    #[test]
    fn an_entry_with_a_separate_stop_never_asks_for_another_try() {
        let targets = ["9", "20"].map(|id| (id.to_owned(), None));
        let mut cover = Cover::new("Hyperliquid", 10., vec![], targets.into());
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

    /// A small whole position with its separate stop, whose entry then ended with 0.2 filled.
    fn grown() -> (Cover, Store, Box<PlaceOrderOpts>) {
        let mut store = Store::default();
        let targets = vec![("9".to_owned(), None)];
        let mut cover = Cover::new("Hyperliquid", 10., vec![], targets);
        cover.judge(entry(), (0.1, 3.), attached(), []);
        let part = cover.judged.pop().unwrap();
        cover.measure(part, 0.1, &store, 0.1);
        let placed = cover.next(&store, |_| Ok("small".into()));
        assert!(matches!(placed, Next::Place(stop) if stop.amount == 0.1));
        store.upsert_order(listed("50", "small", 0.1));
        assert_eq!(cover.shown(&store).unwrap().id, "9");
        match cover.closed(0.2, 0.1, |_| Ok("all".into())) {
            Closed::Place(stop) => (cover, store, stop),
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
        let (mut cover, mut store, stop) = grown();
        assert_eq!((stop.amount, stop.price), (0.2, Some(80.)));
        assert!(
            cover.placing() && told(&mut cover).is_empty(),
            "not listed yet"
        );
        store.upsert_order(listed("51", "all", 0.2));
        assert_eq!(
            cover.shown(&store).unwrap().id,
            "50",
            "only now the smaller one"
        );
        let said = told(&mut cover);
        assert!(
            said.contains("0.2 filled. A separate stop at 80 covers the filled part"),
            "{said}"
        );
        assert!(matches!(cover.next(&store, |_| panic!()), Next::Done));
    }

    #[test]
    fn a_stop_for_all_of_it_that_fails_is_told_and_the_smaller_one_stays() {
        let (mut cover, store, _) = grown();
        let refused = VenueError::new("No").outcome(Outcome::Rejected);
        let definite = Proof {
            definite: true,
            too_small: true,
            ..Proof::default()
        };
        assert!(matches!(
            cover.failed(refused, definite, Some(&store)),
            Failed::GoOn
        ));
        let said = told(&mut cover);
        assert!(
            said.contains("A stop for all of it was refused by Hyperliquid"),
            "{said}"
        );
        assert!(said.contains("is for 0.1 only"), "{said}");
        assert!(
            matches!(cover.next(&store, |_| panic!()), Next::Done),
            "nothing more is sent"
        );

        let (mut cover, store, _) = grown();
        let lost = VenueError::new("?").outcome(Outcome::Unknown);
        let Failed::End(error) = cover.failed(lost, Proof::default(), Some(&store)) else {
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
        let mut store = Store::default();
        let mut cover = Cover::new("BloFin", 0., vec![], vec![("9".to_owned(), None)]);
        cover.judge(entry(), (1., 3.), attached(), []);
        let part = cover.judged.pop().unwrap();
        cover.measure(part, 1., &store, 0.1);
        cover.next(&store, |_| Ok("id".into()));
        store.upsert_order(listed("50", "id", 1.));
        cover.shown(&store);
        let refused = VenueError::new("No permission").outcome(Outcome::Rejected);
        let definite = Proof {
            definite: true,
            ..Proof::default()
        };
        assert!(matches!(
            cover.failed(refused, definite, Some(&store)),
            Failed::GoOn
        ));
        let Next::Held(error) = cover.next(&store, |_| panic!("no second stop")) else {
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
