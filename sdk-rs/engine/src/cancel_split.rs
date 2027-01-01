//! One cancel command for several orders, given to its venue in parts (TEAL-1306), so a
//! refusal about one order never keeps another from its cancel. The parts share the command
//! ID and run one after another; the caller gets one terminal with every order's own result.
use crate::error::{ErrorKind, Outcome, Partial, VenueError, with_detail};
use crate::model::{CancelOrderRef, Order, PlaceOrderOpts};
use crate::order_locks::{Busy, OrderLocks};
use crate::write_plan::{AppliedEffect, Element, ElementOutcome, ElementOutcomes, ElementResult};
use crate::{Command, CommandId, Store};
use std::collections::VecDeque;

/// Which cancels may share one part: those with an equal key, up to `max` orders. A venue whose
/// part takes several requests orders and paces them itself, and says which were never sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CancelGroup {
    pub key: u8,
    pub max: usize,
    /// The request names one symbol, so only that symbol's orders share it.
    pub one_symbol: bool,
}

impl CancelGroup {
    pub const ALONE: Self = Self {
        key: 0,
        max: 1,
        one_symbol: false,
    };
}

/// Why a named stop-loss or take-profit was not cancelled: a live entry keeps it.
pub const HELD_LEG: &str = "its entry wasn’t cancelled, so it was kept";
/// The same when its entry ended with part of it filled, which the stop still protects.
pub const PART_FILLED_LEG: &str = "part of its entry had already filled, so it was kept";

/// The sentence for a kept leg. The app translates the part-filled one by its exact words
/// (`cancel-held-entry-part-filled`).
pub fn kept_leg(id: &str, why: &str) -> String {
    format!("Order {id} was not cancelled: {why}.")
}

/// A cancel's rows by the order each is for, never by the order they were sent in: a row gets
/// the place in `named` of its own order. A row for an order `named` lacks, or a second one for
/// the same order, counts on after them.
pub fn rows_by_order(
    named: &[String],
    rows: impl IntoIterator<Item = (Option<String>, ElementOutcome)>,
) -> Vec<ElementOutcome> {
    use crate::order_locks::native;
    let mut placed: Vec<ElementOutcome> = Vec::new();
    let mut beside = Vec::new();
    for (own, mut row) in rows {
        // A leg that is part of an order shares its native ID; the order itself comes first.
        let at = own.and_then(|own| {
            (named.iter().position(|id| *id == own))
                .or_else(|| named.iter().position(|id| native(id) == native(&own)))
        });
        match at.filter(|at| placed.iter().all(|row| row.element.index != *at)) {
            Some(at) => {
                row.element.index = at;
                placed.push(row);
            }
            None => beside.push(row),
        }
    }
    placed.sort_by_key(|row| row.element.index);
    for (index, row) in beside.iter_mut().enumerate() {
        row.element.index = named.len() + index;
    }
    placed.append(&mut beside);
    placed
}

/// An order whose cancel moves a stop-loss or take-profit along with its entry's.
fn protective(order: &Order) -> bool {
    use crate::model::OrderType;
    matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
}

/// Why an order was not cancelled, as the trader reads it.
#[derive(Clone, PartialEq)]
enum Why {
    Refused(String),
    NotSent(String),
    Unconfirmed,
    /// An edit before it was not confirmed.
    Changed,
    /// Found gone: what its own status proves, in the words of `gone_order` (TEAL-1262).
    Gone(String),
    /// Kept by its venue so its filled part keeps a stop (`CANCEL_HELD`), in the venue's words.
    Held(String),
    /// Not in the open orders list, which is complete or still loading.
    Missing {
        loaded: bool,
    },
    /// More than one open order has this client ID, so it says nothing about which is meant.
    Shared(String),
}

#[derive(Clone)]
enum Ending {
    Cancelled,
    Failed(Why, Box<VenueError>),
}

struct Target {
    id: String,
    /// The symbol its row or the caller names, for the texts.
    symbol: String,
    /// The order it ends with: an entry and its own stop-loss and take-profit are one family.
    family: String,
    known: bool,
    /// The venue accepted it and can cancel it, though its row had not arrived.
    acknowledged: bool,
    /// Its ID is a client ID that more than one open order has.
    shared: bool,
    /// For a stop-loss or take-profit whose own entry is not listed: the unlisted orders the
    /// cancel names that may be that entry (TEAL-1361).
    behind: Vec<usize>,
    /// Found gone and then read as cancelled, which may be after a partial fill.
    gone: bool,
    /// Another command has the order: its cancel ends this one too, an edit goes first.
    busy: Option<Busy>,
    /// The entry it is an attached stop-loss or take-profit of.
    entry: Option<String>,
    /// An edit of it, or of the entry it belongs to, had no answer or none that names the order
    /// it left, so a cancel accepted after that proves nothing.
    hidden: bool,
    /// The ID it had before an edit gave it this one.
    was: Option<String>,
    ending: Option<Ending>,
}

struct Split {
    command: CommandId,
    /// `own_orders` of a cancel that names each symbol.
    named: Option<bool>,
    /// The trader's "cancel anyway".
    without_stop: bool,
    targets: Vec<Target>,
    queue: VecDeque<Vec<usize>>,
    /// The part the venue has now; empty between two parts.
    running: Vec<usize>,
    /// The part found an order gone, and the engine is reading how that order ended.
    proving: bool,
    loaded: bool,
    /// It arrived under its host's send authority.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    fenced: bool,
    stopped: Option<VenueError>,
    /// `Venue::unclear_cancel_stops_the_rest`.
    halts_unclear: bool,
    /// `Venue::halves_unsent_cancels`.
    halves: bool,
    /// `Venue::splits_cancels`: else its free orders stay one request.
    parts: bool,
    /// What went wrong beside the orders it names, such as a cancelled entry's stop that may
    /// still be open.
    asides: Vec<VenueError>,
    /// The failure of the cancel that already had the one order this names, in its own words.
    shared: Option<VenueError>,
    done: Option<String>,
}

/// A placement or an edit under way.
struct Write {
    command: CommandId,
    /// The symbols it names; `None`: unknown.
    symbols: Option<Vec<String>>,
    /// The order it changes; `None`: it places new ones.
    edits: Option<String>,
    /// The orders it places, in turn.
    places: Vec<Placed>,
    /// `Splits::told` when it began: an earlier end is of no order it places.
    began: u64,
    /// When the venue last accepted a request of it: a list read since shows what that left.
    accepted: Option<u64>,
}

struct Placed {
    symbol: String,
    client_id: Option<String>,
    /// It can only reduce a position.
    closes: bool,
    rests: bool,
}

/// An order an answer named that no row shows yet.
struct Landed {
    id: String,
    /// The ID it had before an edit.
    was: Option<String>,
    /// The symbols it may be on; `None`: unknown.
    symbols: Option<Vec<String>>,
    /// A complete list asked for since shows it, unless it has ended.
    accepted: u64,
    at: f64,
    left: Left,
}

/// What is known of a [`Landed`] order.
#[derive(Clone, Copy, PartialEq)]
enum Left {
    Accepted,
    /// A complete list since does not show it, which proves nothing for [`LAND_MS`].
    Missed,
    /// Its placement had no answer: the ID is its caller's, if any.
    Unanswered,
}

impl Landed {
    fn on(&self, symbol: &str) -> bool {
        let symbols = self.symbols.as_ref();
        symbol.is_empty() || symbols.is_none_or(|own| own.iter().any(|own| own == symbol))
    }

    /// Its own row names it now, under this ID or another. The kept copy of a row that a list left out
    /// does not count, and a leg's row says nothing about its entry.
    fn shown(&self, store: &Store) -> bool {
        let own = |row: &Order| {
            row.parent_id.is_none() && row.client_order_id.as_deref() == Some(&self.id)
        };
        store.order(&self.id).is_some() || store.orders().iter().any(own)
    }

    /// A complete list was read since it was accepted.
    fn listed(&self, locks: &OrderLocks) -> bool {
        match &self.symbols {
            Some(own) => own.iter().all(|own| locks.listed_since(own, self.accepted)),
            None => locks.listed_since("", self.accepted),
        }
    }
}

/// An order whose row still has to say which symbol it is on, or whether it opens or closes: the
/// command that named it had several symbols, or orders of both kinds.
struct Stray {
    id: String,
    closes: Closes,
    crossed: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Closes {
    No,
    Mixed,
    All,
}

impl Write {
    fn closes(&self) -> Closes {
        match (self.closing(), self.places.len()) {
            (0, _) => Closes::No,
            (closing, all) if closing == all => Closes::All,
            _ => Closes::Mixed,
        }
    }

    fn closing(&self) -> usize {
        self.places.iter().filter(|own| own.closes).count()
    }

    /// The orders `answer` names that may still be open and that no row shows.
    fn landed(self, answer: &Answer, locks: &OrderLocks, at: f64) -> Vec<Landed> {
        // A list asked for before now may have been read too early.
        let accepted = self.accepted.unwrap_or_else(|| locks.token() + 1);
        let new = |id: &String, was, symbols| Landed {
            id: id.clone(),
            was,
            symbols,
            accepted,
            at,
            left: Left::Accepted,
        };
        let Answer::Orders(ids) = answer else {
            let lost = matches!(answer, Answer::Lost | Answer::Unnamed);
            let rests = self.places.iter().filter(|own| lost && own.rests);
            let unanswered = rests.map(|own| Landed {
                left: Left::Unanswered,
                ..new(
                    &own.client_id.clone().unwrap_or_default(),
                    None,
                    Some(vec![own.symbol.clone()]),
                )
            });
            return unanswered.collect();
        };
        if let Some(edited) = self.edits {
            let id = answer.renames().filter(|id| **id != edited);
            return Vec::from_iter(id.map(|id| new(id, Some(edited), self.symbols)));
        }
        if self.places.iter().all(|own| !own.rests) {
            return Vec::new();
        }
        // An answer need not keep the order of its request, so only a client ID tells which is which.
        let named = |id: &String| {
            let own = |own: &&Placed| own.client_id.as_ref() == Some(id);
            self.places.iter().find(own)
        };
        ids.iter()
            .filter(|id| named(id).is_none_or(|own| own.rests))
            .map(|id| {
                let symbols = named(id).map(|own| vec![own.symbol.clone()]);
                new(id, None, symbols.or_else(|| self.symbols.clone()))
            })
            .collect()
    }

    fn on(&self, symbol: &str) -> bool {
        symbol.is_empty()
            || (self.symbols.as_ref()).is_none_or(|own| own.iter().any(|name| name == symbol))
    }

    /// Whether every order it names is on `symbol`.
    fn only_on(&self, symbol: &str) -> bool {
        symbol.is_empty()
            || (self.symbols.as_ref()).is_some_and(|own| own.iter().all(|name| name == symbol))
    }

    /// Whether a complete order list read after its answer shows all it left.
    fn listed(&self, locks: &OrderLocks) -> bool {
        let Some((at, symbols)) = self.accepted.zip(self.symbols.as_ref()) else {
            return false;
        };
        symbols.iter().all(|symbol| locks.listed_since(symbol, at))
    }
}

/// A cancel-all, and all that is known of what it runs beside.
///
/// With nothing in its way it goes out as it came (`Stage::Whole`). Else, where the venue locks its
/// orders or a stop is still being placed, the free ones are cancelled by ID at once and the rest
/// once `beside` has answered: with the symbol's own cancel-all when nothing was placed meanwhile,
/// else by ID. Elsewhere the cancel-all itself goes first, and by ID what `beside` left after it.
struct Sweep {
    command: CommandId,
    symbol: String,
    /// It arrived under its host's send authority.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    fenced: bool,
    /// The commands it waits for: those under way when it began.
    beside: Vec<CommandId>,
    /// The orders it cancels, under the IDs they have now: open when it began, or opening ones
    /// placed by `beside` or since.
    covers: Vec<String>,
    /// Those only an answer has named, also of `kept`, until the venue lists them: any other one
    /// without a row has ended.
    unlisted: Vec<String>,
    /// The IDs only an answer gave: of new orders, and of edited ones.
    arrived: Vec<String>,
    /// Those a symbol-wide request may not know: of edited orders, and of orders accepted before.
    by_name: Vec<String>,
    /// Those of them the symbol-wide request was still to reach when they were placed.
    reached: Vec<String>,
    /// The orders its first request names.
    asked: Vec<String>,
    /// Those an answer to it, or to a cancel beside it, proved cancelled. None is asked for again.
    settled: Vec<String>,
    /// Those of them that had filled before, so this did not cancel them.
    filled: Vec<String>,
    /// Those such an answer left open: not asked for again either, but only a row ends them.
    doubted: Vec<String>,
    /// Accepted orders without a row whose cancel the exchange did not confirm. A list without them is
    /// no answer: it may not show them yet.
    unheard: Vec<String>,
    /// The IDs some of those had before an edit.
    were: Vec<String>,
    /// Stops, take-profits and closing orders placed by `beside` or since. They stay.
    kept: Vec<String>,
    /// Something was placed after it began, so a symbol-wide request could reach that too.
    placed_since: bool,
    /// An order of `beside` or since has no answer, or none that names its order.
    unanswered: bool,
    /// One was accepted without a readable ID: only the symbol's own cancel-all is sure to
    /// reach it.
    unnamed: bool,
    /// How many stops and closing orders were, or had no answer. They stay, and each needs a row of
    /// its own to say so.
    unnamed_stops: usize,
    /// Placements admitted while a symbol-wide request was on its way: it may have come before them
    /// or after.
    crossed: Vec<CommandId>,
    /// The orders those named.
    crossing: Vec<String>,
    /// Orders not told apart yet. None is asked for by ID.
    strays: Vec<Stray>,
    /// An earlier order on the symbol was unconfirmed when it began.
    uncertain: bool,
    /// Some order was cancelled ahead of the last request.
    begun: bool,
    /// Its first request names orders, as a symbol-wide one can't go out beside the others.
    by_id: bool,
    /// The request the venue has is symbol-wide.
    wide: bool,
    /// Its first request was seen to leave: a venue may keep it queued.
    sent: bool,
    /// `Capabilities::symbol_cancel_misses_unseen`.
    misses: bool,
    /// `Venue::splits_cancels`: no order of a cancel by ID keeps another from its own.
    parts: bool,
    /// `Venue::symbol_cancel_passes_cancelled`.
    passes_cancelled: bool,
    /// `Venue::cancel_needs_stored_order`.
    needs_row: bool,
    /// Every order asked for by ID, each time.
    asks: Vec<String>,
    /// Where a cancel by ID stopped: it goes last the next time, so it stops no other again.
    stopped_at: Vec<String>,
    /// The request the venue has ends with the proof of its gone orders.
    proving: bool,
    /// What that proof said of a symbol-wide first request: the rest is still cancelled first.
    verdict: Option<VenueError>,
    look: Look,
    /// It is the cancel of everything left on the account, after the others (`begin_account`).
    last_of_all: bool,
    /// Its opening orders with how much of each had filled when it began, and the positions then.
    openers: Vec<(String, f64)>,
    /// It keeps the stop of an order that filled meanwhile; a nuke doesn't.
    keeps_filled: bool,
    /// `Store::filled_mark` then.
    filled_mark: u64,
    held: Vec<(String, crate::model::PositionSide, f64)>,
    /// How often it asked for the exchange's list.
    looks: u8,
    /// The same with each repeat of a list that was not whole.
    reads: u8,
    /// Since when it waits for the list it is owed.
    owed_at: Option<f64>,
    /// When the user is told that it still looks, once.
    say_at: Option<f64>,
    /// When the list is asked for again: the last one was not whole, or a page's source said nothing.
    again_at: Option<f64>,
    stage: Stage,
}

/// What a cancel-all whose request names our own rows still has to learn from the exchange's own
/// list (`Venue::symbol_cancel_needs_list`).
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Look {
    /// The exchange's own request reaches every order.
    Never,
    Owed,
    /// The last one was not whole, so it is owed once more.
    Again,
    /// Asked for in this epoch, and waited for until then.
    Asked(u64, f64),
    /// It came whole.
    Seen,
    /// No complete list came in time, or each one showed another order.
    Missed,
}

/// How long one list may take.
pub(crate) const LIST_WAIT_MS: f64 = 5_000.;
/// After this long the user is told that the cancel still looks.
pub(crate) const SAY_AFTER_MS: f64 = 1_000.;
/// How long an accepted order can be missing from a complete list and still be open (TEAL-1469).
pub(crate) const LAND_MS: f64 = 60_000.;
/// An exchange's list may still show an order for a moment after its cancel: it is read again, after
/// twice as long each time.
pub(crate) const AGAIN_AFTER_MS: f64 = 500.;
/// How long a list waits for the cancels of other coins that are still being answered, to serve them too.
pub(crate) const GATHER_MS: f64 = 1_000.;
/// The most reads one cancel-all of a coin may take; then it is not confirmed.
pub(crate) const MAX_READS: u8 = 6;
/// The most coins asked for at once where the exchange only lists one coin at a time.
pub(crate) const LISTS_AT_ONCE: usize = 4;
/// Each look follows cancels that the one before called for; the last finds nothing new.
const LOOKS: u8 = 3;

#[derive(Clone, Copy, PartialEq)]
enum Stage {
    /// The venue has it as it came, and nothing follows.
    Whole,
    /// The venue has the first request: the free orders' cancel, or the cancel-all itself.
    First,
    Waiting,
    /// The venue has the last request.
    Last,
}

/// What is due next.
pub(crate) enum Next {
    Send(Command),
    /// Nothing is left to send: the command ends.
    Ends(CommandId, Result<String, VenueError>),
}

/// How a cancel goes on from entry.
pub(crate) enum Begun {
    /// As it came.
    Whole,
    /// With this first part.
    Part(Command),
    /// Nothing to send until another command ends.
    Waits,
}

/// How a venue takes a cancel's orders.
pub(crate) struct Shape {
    pub(crate) fenced: bool,
    pub(crate) halts_unclear: bool,
    /// `Venue::halves_unsent_cancels`.
    pub(crate) halves: bool,
    /// `Venue::splits_cancels`.
    pub(crate) parts: bool,
    /// `Venue::symbol_cancel_passes_cancelled`.
    pub(crate) passes_cancelled: bool,
    /// `Venue::symbol_cancel_names_accepted`.
    pub(crate) names_accepted: bool,
    /// `Venue::cancel_needs_stored_order`.
    pub(crate) needs_row: bool,
    /// `Venue::symbol_cancel_needs_list`.
    pub(crate) needs_list: bool,
}

#[derive(Default)]
pub(crate) struct Splits {
    active: Vec<Split>,
    sweeps: Vec<Sweep>,
    /// Every placement and edit under way.
    writes: Vec<Write>,
    /// What those that ended left, until the venue says how it stands.
    landed: Vec<Landed>,
    /// The orders the venue said have ended while an answer that may name them is still to come, each
    /// with its number among all it said.
    over: Vec<(u64, String)>,
    /// How many ends the venue has told.
    told: u64,
    /// The symbols (empty: the account) whose cancel-all ended Unknown, until a complete list asked for in this epoch or later.
    doubts: Vec<(String, u64)>,
    /// The IDs edits gave orders that a cancel here still names.
    renamed: Vec<String>,
    /// When the engine's current event came.
    pub(crate) now: f64,
    /// The last cancel-all that takes no look at the exchange's list (`VenueAction::CancelKnownOrders`).
    pub(crate) known_only: Option<CommandId>,
    dispatching: Option<CommandId>,
    /// Orders of cancels that ended at their venue and wait for a gone order's proof.
    #[cfg(feature = "gone-orders")]
    gone: Vec<(CommandId, Vec<String>)>,
}

/// What a venue's terminal means for its command.
pub(crate) enum Terminal {
    /// The caller's own terminal.
    Ends(Result<String, VenueError>),
    /// One part's: the next part is still to be sent.
    Held,
}

/// What the proof of a cancel's gone orders ends.
#[cfg(feature = "gone-orders")]
pub(crate) enum Proven {
    /// A command that was never split.
    Whole(Result<String, VenueError>),
    Part(Terminal),
}

/// The host ended the command between two parts, so no further cancel goes out.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn withdrawn() -> VenueError {
    VenueError::new("The request ended before this cancel was sent")
        .kind(ErrorKind::Timeout)
        .outcome(Outcome::NotSent)
}

impl Splits {
    /// Notes a placement or edit that passed entry.
    pub(crate) fn admitted(&mut self, asked: &Command, store: &Store) {
        let closing =
            |own: &PlaceOrderOpts| crate::order_minimum::closing(own, store.market(&own.symbol));
        let rests = |own: &PlaceOrderOpts| {
            use crate::model::{OrderType::Market, TimeInForce};
            let now = [TimeInForce::ImmediateOrCancel, TimeInForce::FillOrKill];
            own.kind != Market && !own.time_in_force.is_some_and(|own| now.contains(&own))
        };
        let write = match asked {
            Command::PlaceOrders { command, orders } => Write {
                command: *command,
                symbols: Some(orders.iter().map(|own| own.symbol.clone()).collect()),
                edits: None,
                places: orders
                    .iter()
                    .map(|own| Placed {
                        symbol: own.symbol.clone(),
                        client_id: own.client_order_id.clone(),
                        closes: closing(own),
                        rests: rests(own),
                    })
                    .collect(),
                began: self.told,
                accepted: None,
            },
            Command::AmendOrder { command, id, .. }
            | Command::AmendOrderWithSymbol { command, id, .. } => {
                let said = match asked {
                    Command::AmendOrderWithSymbol { symbol, .. } if !symbol.is_empty() => {
                        Some(symbol.clone())
                    }
                    _ => None,
                };
                Write {
                    command: *command,
                    symbols: (store.last_known_order(id))
                        .or_else(|| store.last_known_order(crate::order_locks::native(id)))
                        .map(|row| row.symbol.clone())
                        .or(said)
                        .map(|symbol| vec![symbol]),
                    edits: Some(id.clone()),
                    places: Vec::new(),
                    began: self.told,
                    accepted: None,
                }
            }
            _ => return,
        };
        for own in self.sweeps.iter_mut().filter(|own| own.follows(&write)) {
            if write.edits.is_none() {
                own.placed_since = true;
                if own.wide && own.stage != Stage::Waiting {
                    own.crossed.push(write.command);
                }
            }
        }
        self.writes.push(write);
    }

    /// Lets go of the accepted orders whose state the venue has told since.
    fn catch_up(&mut self, store: &Store, locks: &OrderLocks) {
        (self.doubts).retain(|(on, since)| !locks.listed_since(on, *since));
        let sweeps = &mut self.sweeps;
        self.landed.retain(|own| {
            let shown = own.shown(store);
            if shown && own.left == Left::Unanswered {
                (sweeps.iter_mut()).for_each(|sweep| sweep.unheard.retain(|id| *id != own.id));
            }
            !shown && (own.left == Left::Accepted || self.now - own.at < LAND_MS)
        });
        let accepted = self
            .landed
            .iter_mut()
            .filter(|own| own.left == Left::Accepted);
        let mut listed = Vec::new();
        for own in accepted.filter(|own| own.listed(locks)) {
            own.left = Left::Missed;
            listed.push(own.id.clone());
        }
        self.leave(&listed);
    }

    /// Nothing of `ids` is open any more.
    fn forget(&mut self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        self.landed.retain(|own| !ids.contains(&own.id));
        self.leave(ids);
    }

    /// No cancel-all under way waits for `ids` any more.
    fn leave(&mut self, ids: &[String]) {
        for own in &mut self.sweeps {
            own.unlisted.retain(|id| !ids.contains(id));
            own.strays.retain(|own| !ids.contains(&own.id));
        }
    }

    /// The venue said that order `id` has ended. That may come before the answer that names it.
    pub(crate) fn over(&mut self, id: &str) {
        let id = id.to_owned();
        self.forget(std::slice::from_ref(&id));
        if !self.writes.is_empty() {
            self.over.push((self.told, id));
            self.told += 1;
        }
    }

    /// The symbols (empty: the account) on which an accepted order has no row yet, or a cancel-all
    /// ended Unknown: what the next cancel-all would not be sure of either.
    pub(crate) fn unconfirmed(&self, store: &Store, locks: &OrderLocks) -> Vec<String> {
        let account = [String::new()];
        let landed = (self.landed.iter())
            .filter(|own| own.left == Left::Accepted && !own.shown(store) && !own.listed(locks));
        let doubts = (self.doubts.iter()).filter(|(on, since)| !locks.listed_since(on, *since));
        let mut on: Vec<String> = landed
            .flat_map(|own| own.symbols.as_deref().unwrap_or(&account).to_vec())
            .chain(doubts.map(|(on, _)| on.clone()))
            .collect();
        on.sort();
        on.dedup();
        on
    }

    /// A cancel-all on `symbol` ended with `result`.
    fn doubt(&mut self, symbol: String, result: &Result<String, VenueError>, locks: &OrderLocks) {
        if (result.as_ref()).is_err_and(|error| error.outcome == Some(Outcome::Unknown)) {
            self.doubts.retain(|(on, _)| *on != symbol);
            self.doubts.push((symbol, locks.token() + 1));
        }
    }

    /// Whether something waits for a list newer than any asked for in epoch `at`.
    pub(crate) fn wants_newer(&self, at: u64) -> bool {
        self.doubts.iter().any(|(_, since)| *since > at)
    }

    /// The venue accepted a request of `command` in epoch `at`.
    pub(crate) fn accepted(&mut self, command: CommandId, at: impl FnOnce() -> u64) {
        if let Some(write) = self.writes.iter_mut().find(|own| own.command == command) {
            write.accepted = Some(at());
        }
    }

    /// Notes a cancel-all on `symbol` (empty: the account) that goes out as it came, whatever it
    /// runs beside.
    pub(crate) fn begin_whole(
        &mut self,
        command: CommandId,
        symbol: &str,
        store: &Store,
        locks: &OrderLocks,
        misses: bool,
    ) {
        let mut own = Sweep::new(command, symbol, misses, locks);
        let writes = self.writes.iter().filter(|write| write.on(symbol));
        own.beside = writes.map(|write| write.command).collect();
        own.covers = open_on(symbol, store).map(|row| row.id.clone()).collect();
        self.sweeps.push(own);
    }

    /// The cancel-alls whose symbol-wide first request has not been seen to leave.
    pub(crate) fn unsent(&self) -> Vec<CommandId> {
        let waits = |own: &&Sweep| own.wide && !own.sent;
        self.sweeps
            .iter()
            .filter(waits)
            .map(|own| own.command)
            .collect()
    }

    pub(crate) fn sent(&mut self, command: CommandId) {
        for own in self.sweeps.iter_mut().filter(|own| own.command == command) {
            own.sent = true;
        }
    }

    /// Takes a cancel-all over when other commands have some of its orders, or place new ones.
    /// `locked`: the venue's orders are locked, so the cancel-all cannot go out beside those.
    pub(crate) fn begin_all(
        &mut self,
        command: &Command,
        store: &Store,
        locks: &OrderLocks,
        locked: bool,
        shape: &Shape,
        misses: bool,
    ) -> Begun {
        let Command::CancelSymbolOrders { command, symbol } = command else {
            return Begun::Whole;
        };
        if self.sweeps.iter().any(|own| own.command == *command) {
            return Begun::Whole;
        }
        self.catch_up(store, locks);
        let writes = self.writes.iter().filter(|own| own.on(symbol));
        // A stop still being placed must not be caught by a request for the whole symbol.
        let by_id = locked || writes.clone().any(|own| own.closes() != Closes::No);
        let mut beside: Vec<CommandId> = writes.clone().map(|own| own.command).collect();
        // An order that is being changed counts whatever its row says meanwhile.
        let mut covers: Vec<String> = writes.filter_map(|own| own.edits.clone()).collect();
        covers.extend(open_on(symbol, store).map(|own| own.id.clone()));
        covers.sort_unstable();
        covers.dedup();
        if locked {
            beside.extend(locks.cancels_on(symbol));
        }
        let mut own = Sweep::new(*command, symbol, misses, locks);
        own.fenced = shape.fenced;
        own.parts = shape.parts;
        own.passes_cancelled = shape.passes_cancelled;
        own.needs_row = shape.needs_row;
        own.covers = covers;
        let alone = beside.is_empty() && !(locked && locks.repairs_on(symbol));
        for landed in &self.landed {
            match landed.left {
                Left::Accepted => {}
                _ if !shape.needs_list => continue,
                Left::Missed => {}
                Left::Unanswered => {
                    if landed.on(symbol) {
                        own.unheard.push(landed.id.clone());
                    }
                    continue;
                }
            }
            // A venue may take the row of a leg for that of its entry.
            let legs = |row: &Order| row.parent_id.as_ref() == Some(&landed.id);
            let named = shape.names_accepted && !store.orders().iter().any(legs);
            // One whose request leaves stops may leave this order, which may be one.
            own.expect(landed, (misses || shape.needs_list) && !named, alone);
        }
        if shape.needs_list {
            own.look = Look::Owed;
            own.remember_fills(store);
        }
        let whole = alone && !shape.needs_list && own.by_name.is_empty() && own.strays.is_empty();
        if whole {
            self.sweeps.push(own);
            return Begun::Whole;
        }
        // With nothing beside it the symbol-wide request goes first, then what that did not name.
        let by_id = by_id && !alone;
        let free: Vec<String> = match by_id {
            true => (free(symbol, store, locks))
                .filter(|id| !own.were.contains(id))
                .collect(),
            false => Vec::new(),
        };
        let waits = by_id && free.is_empty();
        own.beside = beside;
        own.asked.clone_from(&free);
        own.asks.clone_from(&free);
        own.by_id = by_id;
        own.wide = !by_id;
        own.stage = if waits { Stage::Waiting } else { Stage::First };
        self.sweeps.push(own);
        match (by_id, waits) {
            (_, true) => Begun::Waits,
            (false, _) => Begun::Whole,
            (true, _) => Begun::Part(Command::CancelOrders {
                command: *command,
                ids: free,
            }),
        }
    }

    /// Takes a cancel by ID over where it goes out in parts, or where another command has one
    /// of its orders.
    pub(crate) fn begin(
        &mut self,
        command: &Command,
        store: &Store,
        shape: Shape,
        busy: impl Fn(&str, &str) -> Option<Busy>,
        group: impl Fn(&Order) -> CancelGroup,
        family: impl Fn(&str, Option<&Order>) -> Option<String>,
    ) -> Begun {
        self.take(command, store, shape, busy, group, family)
            .unwrap_or(Begun::Whole)
    }

    fn take(
        &mut self,
        command: &Command,
        store: &Store,
        shape: Shape,
        busy: impl Fn(&str, &str) -> Option<Busy>,
        group: impl Fn(&Order) -> CancelGroup,
        family: impl Fn(&str, Option<&Order>) -> Option<String>,
    ) -> Option<Begun> {
        let id = command.completion_id()?;
        if self.active.iter().any(|split| split.command == id) {
            return None;
        }
        let (named, asked): (_, Vec<(&str, &str)>) = match command {
            Command::CancelOrders { ids, .. } | Command::CancelOrdersWithoutStop { ids, .. } => {
                (None, ids.iter().map(|id| (id.as_str(), "")).collect())
            }
            Command::CancelOrdersWithSymbols {
                orders, own_orders, ..
            } => (
                Some(*own_orders),
                orders.iter().map(|o| (&*o.id, &*o.symbol)).collect(),
            ),
            _ => return None,
        };
        let any_busy = asked.iter().any(|(id, symbol)| busy(id, symbol).is_some());
        if !any_busy && (asked.len() < 2 || !shape.parts) {
            return None;
        }
        let mut targets: Vec<Target> = asked
            .into_iter()
            .map(|(id, symbol)| {
                let row = store.last_known_order(id);
                let own = row.and_then(Order::attached_to).unwrap_or(id);
                let family = family(id, row);
                let acknowledged = row.is_none() && family.is_some();
                Target {
                    id: id.to_owned(),
                    symbol: row.map_or(symbol, |row| &row.symbol).to_owned(),
                    family: family.unwrap_or_else(|| crate::order_locks::native(own).to_owned()),
                    known: row.is_some() || acknowledged,
                    acknowledged,
                    shared: shared(store, id),
                    behind: Vec::new(),
                    gone: false,
                    busy: busy(id, symbol),
                    entry: entry_of(id, row),
                    hidden: false,
                    was: None,
                    ending: None,
                }
            })
            .collect();
        for at in 0..targets.len() {
            let behind = may_be_entry_of(&targets, at, store, &family);
            targets[at].behind = behind;
        }
        // An order named twice gets one cancel, and both places its result.
        let first = |at: &usize| (0..*at).all(|own| targets[own].id != targets[*at].id);
        let free = |at: &usize| targets[*at].busy.is_none() && first(at);
        let mut parts: Vec<(CancelGroup, Vec<usize>)> = Vec::new();
        let (last, own): (Vec<_>, Vec<_>) = families(
            &targets,
            (0..targets.len()).filter(|at| targets[*at].known && free(at)),
        )
        .into_iter()
        .partition(|family| family.iter().any(|at| !targets[*at].behind.is_empty()));
        for family in own {
            let row = |at: &usize| store.last_known_order(&targets[*at].id);
            let entry = family
                .iter()
                .find(|at| row(at).is_some_and(|order| !protective(order)));
            let listed = entry.or_else(|| family.iter().find(|at| row(at).is_some()));
            let group = listed.and_then(row).map_or(CancelGroup::ALONE, &group);
            let symbol = |at: usize| &targets[at].symbol;
            match parts.iter_mut().find(|(own, part)| {
                *own == group
                    && part.len() + family.len() <= group.max
                    && (!group.one_symbol || symbol(part[0]) == symbol(family[0]))
            }) {
                Some((_, part)) => part.extend(family),
                None => parts.push((group, family)),
            }
        }
        let mut parts: Vec<_> = (parts.into_iter())
            .map(|(_, part)| entries_first(&targets, part, store))
            .collect();
        // Entries before stops: a run that is cut short leaves no live entry without its stop.
        parts.sort_by_key(|part| {
            store
                .last_known_order(&targets[part[0]].id)
                .is_some_and(protective)
        });
        let mut queue = VecDeque::from(parts);
        queue.extend(
            (0..targets.len())
                .filter(|at| !targets[*at].known && free(at))
                .map(|at| vec![at]),
        );
        queue.extend(last);
        if !shape.parts {
            let whole: Vec<usize> = (0..targets.len()).filter(free).collect();
            queue = VecDeque::from([whole]);
            queue.retain(|part| !part.is_empty());
        }
        self.active.push(Split {
            command: id,
            named,
            without_stop: matches!(command, Command::CancelOrdersWithoutStop { .. }),
            targets,
            queue,
            running: Vec::new(),
            proving: false,
            loaded: store.loaded().orders,
            fenced: shape.fenced,
            stopped: None,
            halts_unclear: shape.halts_unclear,
            halves: shape.halves,
            parts: shape.parts,
            asides: Vec::new(),
            shared: None,
            done: None,
        });
        let first = self.active.last_mut()?.next(store, &busy);
        Some(first.map_or(Begun::Waits, Begun::Part))
    }

    /// Whether what the venue answers `command` may be only part of what its caller hears.
    pub(crate) fn has(&self, command: CommandId) -> bool {
        self.active.iter().any(|split| split.command == command)
            || self.sweeps.iter().any(|own| own.command == command)
    }

    /// The running cancels that `command` waits for.
    pub(crate) fn shared(&self, command: CommandId) -> Vec<CommandId> {
        let split = self.active.iter().find(|split| split.command == command);
        let sweep = self.sweeps.iter().find(|own| own.command == command);
        let mut running: Vec<CommandId> = (split.iter())
            .flat_map(|split| &split.targets)
            .filter_map(|target| target.busy)
            .filter(|busy| busy.cancels)
            .map(|busy| busy.command)
            .chain((sweep.iter()).flat_map(|own| own.beside.iter().copied()))
            .filter(|own| self.writes.iter().all(|write| write.command != *own))
            .collect();
        running.sort_unstable();
        running.dedup();
        running
    }

    /// Whether `command` waits here for its next part or for the proof of a gone order, so a
    /// new one may not reuse its ID.
    pub(crate) fn waits(&self, command: CommandId) -> bool {
        self.dispatching != Some(command)
            && (self.active.iter().any(|split| {
                split.command == command && (split.running.is_empty() || split.proving)
            }) || (self.sweeps.iter())
                .any(|own| own.command == command && (own.stage == Stage::Waiting || own.proving)))
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn fenced(&self, command: CommandId) -> bool {
        let split = self.active.iter().find(|s| s.command == command);
        let sweep = self.sweeps.iter().find(|own| own.command == command);
        split.is_some_and(|split| split.fenced) || sweep.is_some_and(|own| own.fenced)
    }

    pub(crate) fn ready(&self, locks: &OrderLocks) -> bool {
        self.active.iter().any(Split::due)
            || self
                .sweeps
                .iter()
                .any(|own| own.due(locks) || own.owed_at.is_none() && self.may_look(own, locks))
            || !self.lists_to_ask(self.now, locks, false).is_empty()
    }

    /// Whether `own` may have the exchange's list read now. The cancel of what is left on the account
    /// lets every other cancel end first, so the list shows what those did not reach.
    fn may_look(&self, own: &Sweep, locks: &OrderLocks) -> bool {
        let others = || {
            self.active.iter().any(|split| split.command != own.command)
                || (self.sweeps.iter())
                    .any(|other| other.command != own.command && !other.last_of_all)
        };
        own.owes_list(locks) && !(own.last_of_all && others())
    }

    /// Takes a cancel of everything on the account over for a venue without one of its own: it waits
    /// for what is under way, has the whole list read, cancels all that shows and looks again.
    pub(crate) fn begin_account(
        &mut self,
        command: CommandId,
        store: &Store,
        locks: &OrderLocks,
        shape: &Shape,
        misses: bool,
        keeps_filled: bool,
    ) {
        if self.sweeps.iter().any(|own| own.command == command) {
            return;
        }
        self.catch_up(store, locks);
        let mut own = Sweep::new(command, "", misses, locks);
        own.fenced = shape.fenced;
        own.parts = shape.parts;
        own.passes_cancelled = shape.passes_cancelled;
        own.needs_row = shape.needs_row;
        own.by_id = true;
        own.wide = false;
        own.last_of_all = true;
        own.look = Look::Owed;
        if keeps_filled {
            own.remember_fills(store);
        }
        own.stage = Stage::Waiting;
        own.beside = self.writes.iter().map(|write| write.command).collect();
        own.beside.extend(locks.cancels_on(""));
        own.covers = open_on("", store).map(|row| row.id.clone()).collect();
        for landed in &self.landed {
            own.expect(landed, true, false);
        }
        self.sweeps.push(own);
    }

    /// As if the venue had accepted order `id` on `symbol` and no row shows it yet.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn accept_unlisted(&mut self, symbol: &str, id: &str, locks: &OrderLocks) {
        self.landed.push(Landed {
            id: id.to_owned(),
            was: None,
            symbols: Some(vec![symbol.to_owned()]),
            accepted: locks.token() + 1,
            at: self.now,
            left: Left::Accepted,
        });
    }

    /// Whether any cancel-all has asked for a list.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn looked(&self) -> bool {
        self.sweeps.iter().any(|own| own.looks > 0)
    }

    /// Notes which cancel-alls are owed a list since now. False when none is new.
    pub(crate) fn note_owed(&mut self, now: f64, locks: &OrderLocks) -> bool {
        let new = self.looking(locks, |own| own.owed_at.is_none());
        for own in (self.sweeps.iter_mut()).filter(|own| new.contains(&own.command)) {
            own.owed_at = Some(now);
            if own.looks == 0 {
                own.say_at = Some(now + SAY_AFTER_MS);
            }
        }
        !new.is_empty()
    }

    /// The cancel-alls that may have a list read now, those of them that are `so`.
    fn looking(&self, locks: &OrderLocks, so: impl Fn(&Sweep) -> bool) -> Vec<CommandId> {
        (self.sweeps.iter())
            .filter(|own| self.may_look(own, locks) && so(own))
            .map(|own| own.command)
            .collect()
    }

    /// The symbols (empty: the account) whose list is asked for now, with one read for all of them.
    /// Nobody asks while a list is on its way: it was asked for too early for who waits now.
    pub(crate) fn lists_to_ask(&self, now: f64, locks: &OrderLocks, apart: bool) -> Vec<String> {
        let mut symbols = Vec::new();
        let mut first = f64::INFINITY;
        for own in self.sweeps.iter().filter(|own| self.may_look(own, locks)) {
            first = first.min(own.owed_at.unwrap_or(now));
            if !symbols.contains(&own.symbol) {
                symbols.push(own.symbol.clone());
            }
        }
        let gathers =
            now < first + GATHER_MS && self.sweeps.iter().any(|own| own.will_owe_list(locks));
        if gathers || self.reads_list() {
            return Vec::new();
        }
        if apart {
            symbols.truncate(LISTS_AT_ONCE);
        }
        symbols
    }

    fn reads_list(&self) -> bool {
        let reads = |own: &Sweep| matches!(own.look, Look::Asked(..));
        self.sweeps.iter().any(reads)
    }

    /// The list on `symbols` was asked for in epoch `at`; `None`: nobody here can ask. A page hears of
    /// whole lists only, so there `repeats` keeps asking.
    pub(crate) fn asked_lists(
        &mut self,
        symbols: &[String],
        at: Option<u64>,
        now: f64,
        repeats: bool,
        locks: &OrderLocks,
    ) {
        let owed = self.looking(locks, |own| symbols.contains(&own.symbol));
        for own in (self.sweeps.iter_mut()).filter(|own| owed.contains(&own.command)) {
            own.looks += u8::from(own.look == Look::Owed);
            own.again_at = None;
            let until = own.owed_at.unwrap_or(now) + LIST_WAIT_MS;
            own.look = match at {
                Some(at) if own.reads < MAX_READS => Look::Asked(at, until),
                _ => Look::Missed,
            };
            own.reads = own.reads.saturating_add(1);
            if repeats {
                own.again_at = Some(now + 2. * own.gap());
            }
        }
    }

    /// The lists still waited for: each symbol with the epoch it was asked for in.
    pub(crate) fn lists_asked(&self) -> impl Iterator<Item = (&str, u64, f64)> {
        self.sweeps.iter().filter_map(|own| match own.look {
            Look::Asked(since, until) => Some((own.symbol.as_str(), since, until)),
            _ => None,
        })
    }

    /// The exchange answered a list asked for in epoch `at`. `whole` says of a symbol (empty: the
    /// account) whether that list shows all its orders: no page is missing and no row unreadable.
    pub(crate) fn lists_read(&mut self, at: u64, now: f64, whole: impl Fn(&str) -> bool) {
        let asked = |own: &&mut Sweep| matches!(own.look, Look::Asked(since, _) if since <= at);
        for own in self.sweeps.iter_mut().filter(asked) {
            if whole(&own.symbol) {
                own.look = Look::Seen;
                own.owed_at = None;
            } else if own.again_at.is_none() {
                own.again_at = Some(now + own.gap());
            }
        }
    }

    /// Notes the lists that are due to be asked for again.
    pub(crate) fn lists_again(&mut self, now: f64) {
        for own in &mut self.sweeps {
            if matches!(own.look, Look::Asked(..))
                && own.again_at.take_if(|at| *at <= now).is_some()
            {
                own.look = Look::Again;
            }
        }
    }

    /// When the next list is given up or the user is told that one is waited for.
    pub(crate) fn lists_due(&self, now: f64) -> Option<f64> {
        let reads = self.reads_list();
        (self.sweeps.iter())
            .filter_map(|own| {
                let (until, gathered) = match own.look {
                    Look::Asked(_, until) => (until, None),
                    Look::Owed | Look::Again => {
                        let at = own.owed_at?;
                        let gathered = Some(at + GATHER_MS).filter(|at| !reads && *at > now);
                        (at + LIST_WAIT_MS, gathered)
                    }
                    _ => return None,
                };
                let first = [own.say_at, own.again_at, gathered].into_iter().flatten();
                Some(first.fold(until, f64::min))
            })
            .min_by(f64::total_cmp)
    }

    /// The symbols (empty: the account) whose cancel-all has looked for a while, each once.
    pub(crate) fn slow_lists(&mut self, now: f64) -> Vec<String> {
        (self.sweeps.iter_mut())
            .filter(|own| matches!(own.look, Look::Owed | Look::Again | Look::Asked(..)))
            .filter_map(|own| {
                own.say_at.take_if(|at| *at <= now)?;
                Some(own.symbol.clone())
            })
            .collect()
    }

    /// Gives up the lists that did not come in time.
    pub(crate) fn expire_lists(&mut self, now: f64) {
        for own in &mut self.sweeps {
            let late = match own.look {
                Look::Asked(_, until) => until <= now,
                Look::Owed | Look::Again => own.owed_at.is_some_and(|at| at + LIST_WAIT_MS <= now),
                _ => false,
            };
            if late {
                own.look = Look::Missed;
            }
        }
    }

    /// What is due next. `dispatched` ends the dispatch it opens.
    pub(crate) fn next(&mut self, store: &Store, locks: &OrderLocks) -> Option<Next> {
        let busy = |id: &str, symbol: &str| locks.busy(id, symbol, store);
        for split in self.active.iter_mut().filter(|split| split.due()) {
            if let Some(part) = split.next(store, &busy) {
                self.dispatching = Some(split.command);
                return Some(Next::Send(part));
            }
        }
        self.catch_up(store, locks);
        let at = self.sweeps.iter().position(|own| own.due(locks))?;
        let own = &mut self.sweeps[at];
        let command = own.command;
        own.look(store);
        own.stage = Stage::Last;
        let last = own.last(store, locks);
        self.dispatching = Some(command);
        Some(match last {
            Some(last) => Next::Send(last),
            None => {
                self.dispatching = None;
                match self.sweep_terminal(command, Ok("[]".into()), store, locks) {
                    Terminal::Ends(result) => Next::Ends(command, result),
                    Terminal::Held => unreachable!("the last request's terminal"),
                }
            }
        })
    }

    /// `command`, which had `named` orders, ended with `result`. Returns the cancels that ended
    /// with it.
    pub(crate) fn ended(
        &mut self,
        command: CommandId,
        named: &[String],
        result: &Result<String, VenueError>,
        store: &Store,
        locks: &OrderLocks,
    ) -> Vec<(CommandId, Result<String, VenueError>)> {
        let answer = Answer::of(result);
        let write = self.writes.iter().any(|own| own.command == command);
        if !write {
            self.landed.retain(|own| {
                !named.contains(&own.id)
                    || (result_for(&own.id, named, result))
                        .is_err_and(|error| !filled_first(&error))
            });
            for own in self.sweeps.iter_mut().filter(|own| own.hears(command)) {
                own.hear(named, result);
            }
        }
        if let Some(at) = self.writes.iter().position(|own| own.command == command) {
            let write = self.writes.swap_remove(at);
            let listed = write.listed(locks);
            for own in self.sweeps.iter_mut().filter(|own| own.follows(&write)) {
                own.note(&write, &answer, listed, store);
            }
            if let (Some(_), Answer::Orders(ids)) = (&write.edits, &answer) {
                let still = |id: &&String| {
                    self.active.iter().any(|own| own.waits_for(command))
                        || self.sweeps.iter().any(|own| own.covers.contains(id))
                };
                let ids: Vec<String> = ids.iter().filter(still).cloned().collect();
                self.renamed.extend(ids);
            }
            self.landed.extend(write.landed(&answer, locks, self.now));
            let over: Vec<String> = self.over.iter().map(|(_, id)| id.clone()).collect();
            self.forget(&over);
            // Only a write that was under way when it was told may yet name one.
            let oldest = self.writes.iter().map(|own| own.began).min();
            self.over
                .retain(|(at, _)| oldest.is_some_and(|began| *at >= began));
        }
        self.catch_up(store, locks);
        for own in &mut self.sweeps {
            own.beside.retain(|id| *id != command);
            own.look(store);
        }
        let mut finished = Vec::new();
        for at in (0..self.active.len()).rev() {
            let id = self.active[at].command;
            if self.active[at].other_ended(command, named, result, &answer)
                && self.active[at].running.is_empty()
                && let Terminal::Ends(result) = self.go_on(at, store)
                && let Terminal::Ends(result) = self.sweep_terminal(id, result, store, locks)
            {
                finished.push((id, result));
            }
        }
        finished
    }

    /// The new IDs of edited orders that a cancel still names, once.
    pub(crate) fn renamed(&mut self) -> Vec<String> {
        std::mem::take(&mut self.renamed)
    }

    pub(crate) fn dispatched(&mut self) {
        self.dispatching = None;
    }

    /// The venue's terminal for `command`: its caller's own, or one part's.
    pub(crate) fn terminal(
        &mut self,
        command: CommandId,
        result: Result<String, VenueError>,
        store: &Store,
        locks: &OrderLocks,
    ) -> Terminal {
        match self.split_terminal(command, result, store) {
            Terminal::Ends(result) => self.sweep_terminal(command, result, store, locks),
            held => held,
        }
    }

    fn sweep_terminal(
        &mut self,
        command: CommandId,
        result: Result<String, VenueError>,
        store: &Store,
        locks: &OrderLocks,
    ) -> Terminal {
        let Some(at) = self.sweeps.iter().position(|own| own.command == command) else {
            return Terminal::Ends(result);
        };
        self.catch_up(store, locks);
        let own = &mut self.sweeps[at];
        own.look(store);
        if own.wide && result.is_ok() {
            // What the symbol-wide request took is cancelled for a cancel-all beside it too.
            let taken = own.taken();
            own.doubted.clear();
            own.settled.extend(taken.iter().cloned());
            for other in self.sweeps.iter_mut().filter(|own| own.hears(command)) {
                let covers = |id: &&String| other.covers.contains(id);
                let settled: Vec<String> = taken.iter().filter(covers).cloned().collect();
                other.begun |= !settled.is_empty();
                other.settled.extend(settled);
            }
        }
        let own = &mut self.sweeps[at];
        if own.stage == Stage::Last
            && own.wide
            && result.is_ok()
            && !own.crossing.is_empty()
            && own.askable(store)
        {
            // An opening order that arrived beside the last request may have missed it.
            own.begun = true;
            own.stage = Stage::Waiting;
            return Terminal::Held;
        }
        if own.stage == Stage::First {
            own.begun |= match &result {
                Ok(_) => true,
                Err(error) => {
                    let mut rows = error.elements.iter().flat_map(|rows| rows.iter());
                    stopped_partway(error) || rows.any(|row| cancelled(&row.result))
                }
            };
            own.stage = Stage::Waiting;
            // The cancel-all itself went first: its failure is the answer.
            if own.wide && result.is_err() {
                let own = self.sweeps.swap_remove(at);
                self.doubt(own.symbol, &result, locks);
                return Terminal::Ends(result);
            }
            if own.by_id {
                let asked = std::mem::take(&mut own.asked);
                own.hear(&asked, &result);
            }
            return Terminal::Held;
        }
        if own.stage == Stage::Last && !own.wide {
            let asked = std::mem::take(&mut own.asked);
            own.hear(&asked, &result);
            // An accepted order without a row had its own cancel: now the list tells the rest.
            let goes_on = result
                .as_ref()
                .err()
                .is_none_or(|error| !stops_the_rest(error));
            if own.look == Look::Owed && goes_on {
                for id in asked.iter().filter(|id| own.unlisted.contains(id)) {
                    if result_for(id, &asked, &result).is_err_and(|error| !found_gone(&error)) {
                        own.unheard.push(id.clone());
                    }
                }
                own.begun |= result.is_ok();
                own.stage = Stage::Waiting;
                return Terminal::Held;
            }
            // What was cancelled since the list was read may have hidden nothing, but only a newer
            // list says so.
            if own.look == Look::Seen && !asked.is_empty() && result.is_ok() {
                own.begun = true;
                if own.looks < LOOKS {
                    own.look = Look::Owed;
                    own.stage = Stage::Waiting;
                    return Terminal::Held;
                }
                own.look = Look::Missed;
            }
            // What it did not get to still has its turn, once.
            if result.as_ref().map_or_else(stopped_partway, |_| true) && own.askable(store) {
                own.begun = true;
                own.stage = Stage::Waiting;
                return Terminal::Held;
            }
        }
        let mut own = self.sweeps.swap_remove(at);
        self.landed
            .retain(|landed| !own.settled.contains(&landed.id));
        own.unanswered |= own.stage == Stage::Last && !own.wide && own.unsaid(store);
        // One that began meanwhile and has no answer yet may still open an order.
        let since = |write: &Write| write.edits.is_none() && write.on(&own.symbol);
        let unheard = own.unheard.iter().any(|id| !own.settled.contains(id));
        let unsure = own.uncertain
            || locks.uncertain(&own.symbol)
            || own.unanswered
            || unheard
            || (own.kept.iter()).any(|id| own.crossing.contains(id) && own.is_open(id, store))
            // Unless the last request reached every order on the symbol.
            || !own.strays.is_empty()
                && !(own.stage == Stage::Last
                    && own.wide
                    && !own.misses
                    && own.strays.iter().all(|stray| !stray.crossed))
            || match own.stage {
                Stage::Whole => own.left_beside(store),
                _ => {
                    own.placed_since && self.writes.iter().any(since)
                        // The order an edit replaced is still there.
                        || own.were.iter().any(|id| is_listed(id, store))
                        || own.doubted.iter().any(|id| own.is_open(id, store))
                }
            };
        let unconfirmed = || {
            let text = match unheard {
                true => crate::error::UNHEARD_AFTER_CANCEL_ALL,
                false => crate::error::UNCERTAIN_AFTER_CANCEL_ALL,
            };
            VenueError::new(text).outcome(Outcome::Unknown)
        };
        let result = match result {
            // Some went out before, so the whole was neither refused nor unsent.
            Err(error) if own.begun && (not_done(&error) || stopped_partway(&error)) => {
                match own.left(store).len() {
                    0 => Ok("[]".into()),
                    count => Err(left_open(count, &own.symbol, error)),
                }
            }
            result => result,
        };
        let result = match own.verdict.take() {
            Some(verdict) if result.is_ok() && !unsure => Err(verdict),
            _ => result,
        };
        let result = match result {
            // Every order it knew is cancelled, but "done" would say nothing is left open.
            Ok(_) if unsure => Err(unconfirmed()),
            Ok(_) if own.look == Look::Missed => {
                let text = crate::error::unlisted_after_cancel_all(&own.symbol, own.cancelled());
                let mut error = VenueError::new(text).outcome(Outcome::Unknown);
                error.presents = true;
                Err(error)
            }
            Ok(_) if own.kept.iter().any(|id| own.is_open(id, store)) => {
                let open = own.kept.iter().filter(|id| own.is_open(id, store));
                let open: std::collections::HashSet<_> =
                    open.map(|id| crate::order_locks::native(id)).collect();
                let mut kept = VenueError::new(crate::error::kept_after_cancel_all(open.len()));
                kept.presents = true;
                Err(kept)
            }
            // Nothing went out, but an earlier order may still arrive.
            Err(error)
                if own.stage != Stage::Whole
                    && error.outcome == Some(Outcome::NotSent)
                    && unsure =>
            {
                Err(unconfirmed())
            }
            result => result,
        };
        self.doubt(own.symbol, &result, locks);
        Terminal::Ends(result)
    }

    fn split_terminal(
        &mut self,
        command: CommandId,
        result: Result<String, VenueError>,
        store: &Store,
    ) -> Terminal {
        let Some(at) = self.active.iter().position(|s| s.command == command) else {
            return Terminal::Ends(result);
        };
        if self.active[at].answers_whole(&result) {
            let split = self.active.swap_remove(at);
            return Terminal::Ends(result.map_err(|error| split.in_callers_order(error)));
        }
        self.active[at].settle(result);
        self.go_on(at, store)
    }

    #[cfg(feature = "gone-orders")]
    pub(crate) fn keep_named(&mut self, command: CommandId, named: Vec<String>) {
        self.gone.push((command, named));
    }

    #[cfg(feature = "gone-orders")]
    pub(crate) fn named_gone(&mut self, command: CommandId) -> Vec<String> {
        let at = self.gone.iter().position(|(own, _)| *own == command);
        at.map_or_else(Vec::new, |at| self.gone.swap_remove(at).1)
    }

    /// The part `command` has at its venue ends with the proof of its gone orders.
    #[cfg(feature = "gone-orders")]
    pub(crate) fn prove(&mut self, command: CommandId) -> bool {
        if let Some(split) = self.active.iter_mut().find(|s| s.command == command) {
            split.proving = true;
            return true;
        }
        let more = |own: &&mut Sweep| own.command == command && own.stage != Stage::Whole;
        let sweep = self.sweeps.iter_mut().find(more);
        sweep.map(|own| own.proving = true).is_some()
    }

    #[cfg(feature = "gone-orders")]
    pub(crate) fn proven(
        &mut self,
        command: CommandId,
        result: Result<String, VenueError>,
        store: &Store,
        locks: &OrderLocks,
    ) -> Proven {
        let mut active = self.active.iter();
        let Some(at) = active.position(|split| split.command == command && split.proving) else {
            let proves = |own: &&mut Sweep| own.command == command && own.proving;
            let Some(own) = self.sweeps.iter_mut().find(proves) else {
                return Proven::Whole(result);
            };
            own.proving = false;
            let result = match result {
                Err(verdict) if own.wide && own.stage == Stage::First => {
                    own.verdict = Some(verdict);
                    Ok(String::new())
                }
                result => result,
            };
            return Proven::Part(self.sweep_terminal(command, result, store, locks));
        };
        self.active[at].proving = false;
        self.active[at].settle_proven(result);
        Proven::Part(match self.go_on(at, store) {
            Terminal::Ends(result) => self.sweep_terminal(command, result, store, locks),
            held => held,
        })
    }

    fn go_on(&mut self, at: usize, store: &Store) -> Terminal {
        self.active[at].keep_stops();
        self.active[at].doubt_edits(store);
        if self.active[at].goes_on() {
            return Terminal::Held;
        }
        Terminal::Ends(self.active.swap_remove(at).join())
    }
}

/// What a placement or edit says about its orders.
enum Answer {
    /// It never had one, or one that proves nothing.
    Lost,
    /// It was accepted without a readable ID.
    Unnamed,
    /// The venue has none of what it asked for: an edited order is as it was.
    Refused,
    /// The orders it has now.
    Orders(Vec<String>),
}

impl Answer {
    fn of(result: &Result<String, VenueError>) -> Self {
        let ids = match result {
            Ok(data) => crate::exchange_cancel::venue_ids(data),
            Err(error) if error.outcome == Some(Outcome::Unknown) => return Self::Lost,
            Err(error) => {
                (error.partial.as_ref()).map_or_else(Vec::new, |own| own.order_ids.clone())
            }
        };
        match result {
            _ if !ids.is_empty() => Self::Orders(ids),
            Err(error) if error.outcome.is_some() => Self::Refused,
            // Its old order is gone and nothing stands in its place.
            Err(error) if error.protection == Some(crate::error::Protection::Unprotected) => {
                Self::Refused
            }
            Err(_) => Self::Lost,
            Ok(_) => Self::Unnamed,
        }
    }

    /// The one ID an edited order has now; several are lots or legs, and none says which it is.
    fn renames(&self) -> Option<&String> {
        match self {
            Self::Orders(ids) => ids.first().filter(|_| ids.len() == 1),
            _ => None,
        }
    }

    /// The edited order may stand under an ID nobody named.
    fn hides(&self) -> bool {
        !matches!(self, Self::Refused) && self.renames().is_none()
    }
}

/// The open orders on `symbol` (empty: every symbol).
fn open_on<'a>(symbol: &'a str, store: &'a Store) -> impl Iterator<Item = &'a Order> + Clone {
    (store.orders().iter())
        .filter(move |order| symbol.is_empty() || order.symbol == *symbol)
        .filter(|order| order.status == crate::model::OrderStatus::Open)
}

/// Those that no command has.
fn free<'a>(
    symbol: &'a str,
    store: &'a Store,
    locks: &'a OrderLocks,
) -> impl Iterator<Item = String> + 'a {
    let listed = |id: &str| store.order(id).is_some();
    open_on(symbol, store)
        // Its entry's cancel ends an attached leg.
        .filter(move |order| !order.attached_to().is_some_and(listed))
        .filter(|order| locks.busy(&order.id, &order.symbol, store).is_none())
        .map(|order| order.id.clone())
}

fn is_listed(id: &str, store: &Store) -> bool {
    (store.order(id)).is_some_and(|row| row.status == crate::model::OrderStatus::Open)
}

/// The venue says this order has ended.
fn is_over(id: &str, store: &Store) -> bool {
    use crate::model::OrderStatus::{Canceled, Closed};
    (store.order(id)).is_some_and(|row| matches!(row.status, Canceled | Closed))
}

/// A row that can only reduce a position.
fn closing_row(row: &Order, store: &Store) -> bool {
    crate::order_minimum::resting_closing(row, store.market(&row.symbol))
}

impl Sweep {
    fn new(command: CommandId, symbol: &str, misses: bool, locks: &OrderLocks) -> Self {
        Self {
            command,
            symbol: symbol.to_owned(),
            fenced: false,
            beside: Vec::new(),
            covers: Vec::new(),
            unlisted: Vec::new(),
            arrived: Vec::new(),
            by_name: Vec::new(),
            reached: Vec::new(),
            asked: Vec::new(),
            settled: Vec::new(),
            filled: Vec::new(),
            doubted: Vec::new(),
            unheard: Vec::new(),
            were: Vec::new(),
            kept: Vec::new(),
            placed_since: false,
            unanswered: false,
            unnamed: false,
            unnamed_stops: 0,
            crossed: Vec::new(),
            crossing: Vec::new(),
            strays: Vec::new(),
            uncertain: locks.uncertain(symbol),
            begun: false,
            by_id: false,
            wide: true,
            sent: false,
            misses,
            parts: false,
            passes_cancelled: false,
            needs_row: false,
            asks: Vec::new(),
            stopped_at: Vec::new(),
            proving: false,
            verdict: None,
            look: Look::Never,
            last_of_all: false,
            openers: Vec::new(),
            keeps_filled: false,
            filled_mark: 0,
            held: Vec::new(),
            looks: 0,
            reads: 0,
            owed_at: None,
            say_at: None,
            again_at: None,
            stage: Stage::Whole,
        }
    }

    /// Whether what `write` leaves is this cancel-all's to know: that under way when it began,
    /// and, unless it went out whole, what began since.
    fn follows(&self, write: &Write) -> bool {
        self.beside.contains(&write.command) || self.stage != Stage::Whole && write.on(&self.symbol)
    }

    /// Whether the answer to cancel `command` is about its orders too: one beside it when it
    /// began, or since.
    fn hears(&self, command: CommandId) -> bool {
        self.command != command && (self.beside.contains(&command) || self.stage != Stage::Whole)
    }

    /// A cancel of `named` ended with `result`.
    fn hear(&mut self, named: &[String], result: &Result<String, VenueError>) {
        let partway = result.as_ref().err().is_some_and(stopped_partway);
        let whole = result.as_ref().is_err_and(|error| error.elements.is_none());
        if whole && named.len() > 1 {
            let ended = |id: &&String| result_for(id, named, result).is_err();
            self.stopped_at.extend(named.iter().find(ended).cloned());
        }
        for id in named.iter().filter(|id| self.covers.contains(id)) {
            match result_for(id, named, result) {
                Ok(_) => {
                    self.settled.push(id.clone());
                    self.begun = true;
                }
                // It filled before its cancel, so nothing of it is left.
                Err(error) if filled_first(&error) => {
                    self.settled.push(id.clone());
                    self.filled.push(id.clone());
                }
                // It says which orders it cancelled before it stopped, so the rest had no turn.
                Err(_) if partway => {}
                Err(error) if matches!(error.outcome, Some(Outcome::Unknown) | None) => {
                    self.doubted.push(id.clone());
                }
                // Refused, or never sent: it may be asked again.
                Err(_) => {}
            }
        }
    }

    /// How many orders it cancelled. The stop and target shown for one order are part of it.
    fn cancelled(&self) -> usize {
        use crate::order_locks::native;
        let ids = self.settled.iter().filter(|id| !self.filled.contains(id));
        let ids: std::collections::HashSet<&str> = ids.map(|id| native(id)).collect();
        ids.len()
    }

    /// The orders a symbol-wide request that went well has ended.
    fn taken(&self) -> Vec<String> {
        let unseen = |id: &&String| {
            self.stage == Stage::Last
                && !(self.misses && self.unlisted.contains(id))
                && !self.crossing.contains(id)
                || !self.arrived.contains(id)
        };
        let reached = self.reached.iter().filter(|_| self.sent && !self.misses);
        (self.covers.iter().filter(unseen))
            .chain(reached)
            .cloned()
            .collect()
    }

    /// Whether one that went out whole left an order of `beside` open, or can't tell.
    fn left_beside(&self, store: &Store) -> bool {
        let elsewhere = |id: &String| {
            let row = store.order(id);
            row.is_some_and(|row| !self.symbol.is_empty() && row.symbol != self.symbol)
        };
        let taken = |id: &String| self.settled.contains(id) || is_over(id, store) || elsewhere(id);
        !self.beside.is_empty() || self.unnamed || !self.arrived.iter().all(taken)
    }

    /// Whether the symbol-wide request does worse than one by ID: it would miss an order without a
    /// row, or name one that is already cancelled.
    fn names_more(&self, store: &Store) -> bool {
        let unlisted = |id: &String| self.unlisted.contains(id);
        let listed = |id: &String| store.order(id).is_some();
        !self.passes_cancelled && self.settled.iter().any(listed)
            || self.misses
                && (self.by_name.iter().any(unlisted)
                    || self.parts && self.arrived.iter().any(unlisted))
    }

    /// The orders it covers that nothing has ended.
    fn left(&self, store: &Store) -> Vec<String> {
        let listed = |id: &str| store.order(id).is_some();
        let mut ids: Vec<String> = Vec::new();
        for id in &self.covers {
            // Its entry's cancel ends an attached leg.
            let row = store.order(id);
            let leg = row.is_some_and(|row| row.attached_to().is_some_and(listed));
            // An edit of an order without a row may turn out to be on another symbol.
            let apart = row.is_some_and(|row| !self.symbol.is_empty() && row.symbol != self.symbol);
            if self.is_open(id, store)
                && !leg
                && !apart
                && !self.settled.contains(id)
                && !ids.contains(id)
            {
                ids.push(id.clone());
            }
        }
        ids
    }

    /// Whether order `id` may be asked for by ID: twice at most, and never after a lost answer.
    fn may_ask(&self, id: &String) -> bool {
        !self.doubted.contains(id) && self.asks.iter().filter(|own| *own == id).count() < 2
    }

    fn askable(&self, store: &Store) -> bool {
        self.left(store).iter().any(|id| self.may_ask(id))
    }

    fn is_open(&self, id: &str, store: &Store) -> bool {
        if store.order(id).is_none() {
            return self.unlisted.iter().any(|own| own == id);
        }
        !is_over(id, store)
    }

    /// Notes an order that was accepted before this cancel-all and has no row yet. `unnamed`: a
    /// symbol-wide request leaves it out. `alone`: nothing else is under way.
    fn expect(&mut self, landed: &Landed, unnamed: bool, alone: bool) {
        let on = |own: &String| self.symbol.is_empty() || *own == self.symbol;
        let symbols = landed.symbols.as_deref();
        if symbols.is_some_and(|own| !own.iter().any(on)) {
            return;
        }
        let id = landed.id.clone();
        if !self.symbol.is_empty() && !symbols.is_some_and(|own| own.iter().all(on)) {
            if unnamed || !alone {
                self.strays.push(Stray {
                    id,
                    closes: Closes::No,
                    crossed: false,
                });
            }
            return;
        }
        if let Some(was) = &landed.was {
            self.covers.retain(|id| id != was);
            self.were.push(was.clone());
        }
        if unnamed {
            self.arrived.push(id.clone());
            self.by_name.push(id.clone());
        }
        self.unlisted.push(id.clone());
        self.covers.push(id);
    }

    /// Notes the IDs an answer gave.
    fn name(&mut self, id: &str) {
        self.arrived.push(id.to_owned());
        self.unlisted.push(id.to_owned());
        if self.wide && !self.sent {
            self.reached.push(id.to_owned());
        }
    }

    fn due(&self, locks: &OrderLocks) -> bool {
        let looks = matches!(self.look, Look::Owed | Look::Again | Look::Asked(..));
        self.turn(locks) && (!looks || self.names_unlisted())
    }

    /// How long it leaves the exchange before the list is read again.
    fn gap(&self) -> f64 {
        AGAIN_AFTER_MS * f64::from(1u32 << self.reads.saturating_sub(1).min(3))
    }

    fn owes_list(&self, locks: &OrderLocks) -> bool {
        matches!(self.look, Look::Owed | Look::Again) && self.turn(locks) && !self.names_unlisted()
    }

    /// Its orders are still being cancelled, and then it is owed a list.
    fn will_owe_list(&self, locks: &OrderLocks) -> bool {
        matches!(self.look, Look::Owed | Look::Again | Look::Seen) && !self.owes_list(locks)
    }

    /// Before the first list, an accepted order without a row is cancelled by its ID: a list may not
    /// show it yet, and would then wrongly say that it has ended.
    fn names_unlisted(&self) -> bool {
        let asks = |id: &String| {
            self.covers.contains(id) && !self.settled.contains(id) && self.may_ask(id)
        };
        self.look == Look::Owed && self.unlisted.iter().any(asks)
    }

    /// Nothing it runs beside is left.
    fn turn(&self, locks: &OrderLocks) -> bool {
        self.stage == Stage::Waiting && self.beside.is_empty() && !locks.repairs_on(&self.symbol)
    }

    /// Notes what `has_filled` compares with later.
    fn remember_fills(&mut self, store: &Store) {
        self.keeps_filled = true;
        self.filled_mark = store.filled_mark();
        self.openers = (open_on(&self.symbol, store).filter(|row| !closing_row(row, store)))
            .map(|row| (row.id.clone(), row.filled))
            .collect();
        self.held = (store.positions().iter())
            .map(|held| (held.symbol.clone(), held.side, held.contracts))
            .collect();
    }

    /// Whether an order filled since this began: a stop nobody knew may then protect what it opened.
    fn has_filled(&self, store: &Store) -> bool {
        let on = |own: &str| self.symbol.is_empty() || own == self.symbol;
        self.keeps_filled
            && (!self.filled.is_empty()
                || (self.openers.iter()).any(|(id, filled)| {
                    let row = store.order(id).or_else(|| store.lost_order(id));
                    // The list read that shows the stop also takes out the rows of ended orders.
                    self.doubted.contains(id)
                        || store.filled_since(self.filled_mark, id, *filled)
                        || row.is_some_and(|row| {
                            row.filled > *filled || row.status == crate::model::OrderStatus::Closed
                        })
                })
                || (store.positions().iter().filter(|now| on(&now.symbol))).any(|now| {
                    let was = (self.held.iter())
                        .find(|(symbol, side, _)| *symbol == now.symbol && *side == now.side)
                        .map_or(0., |(.., contracts)| *contracts);
                    now.contracts > was
                }))
    }

    /// Takes the orders only the exchange's list names. The first list shows what was open when this
    /// began, stops too; a closing order that a later one adds, or that may be one placed since, stays.
    fn adopt(&mut self, store: &Store) {
        let since =
            self.looks > 1 || self.placed_since || self.unnamed_stops > 0 || self.has_filled(store);
        for (id, closes) in self.others(store) {
            match closes && since {
                true => self.kept.push(id),
                false => self.covers.push(id),
            }
        }
    }

    /// `write` ended with `answer`.
    /// `listed`: a complete list read since it was accepted shows what it left.
    fn note(&mut self, write: &Write, answer: &Answer, listed: bool, store: &Store) {
        if listed && matches!(answer, Answer::Unnamed) {
            return;
        }
        if self.stage == Stage::Whole {
            match answer {
                Answer::Orders(ids) => ids.iter().for_each(|id| self.name(id)),
                Answer::Refused => {}
                Answer::Unnamed => self.unnamed = true,
                Answer::Lost => self.unanswered = true,
            }
            return self.look(store);
        }
        if let Some(edited) = &write.edits {
            if let Some(id) = answer.renames() {
                for own in self.kept.iter_mut().filter(|own| *own == edited) {
                    own.clone_from(id);
                }
            }
            let own = self.covers.iter().position(|id| id == edited);
            if let Some(id) = answer.renames().filter(|id| *id != edited)
                && !write.only_on(&self.symbol)
                && store.order(id).is_none()
            {
                self.covers.retain(|own| own != edited);
                return self.strays.push(Stray {
                    id: id.clone(),
                    closes: Closes::Mixed,
                    crossed: false,
                });
            }
            match (own, answer.renames()) {
                (Some(at), Some(id)) if id != edited => {
                    self.covers[at].clone_from(id);
                    self.name(id);
                    self.by_name.push(id.clone());
                    self.were.push(edited.clone());
                }
                // One that arrived since, and has another ID now.
                (None, Some(id)) if id != edited && !self.kept.contains(id) => {
                    self.name(id);
                    self.by_name.push(id.clone());
                    if store
                        .order(edited)
                        .is_some_and(|row| closing_row(row, store))
                    {
                        self.kept.push(id.clone());
                    } else {
                        self.covers.push(id.clone());
                        self.were.push(edited.clone());
                    }
                }
                (_, Some(_)) => {}
                _ => {
                    self.unanswered |= matches!(answer, Answer::Lost);
                    self.unnamed |= answer.hides();
                }
            }
            return;
        }
        let crossed = self.crossed.contains(&write.command);
        let ids = match answer {
            Answer::Orders(ids) => ids,
            Answer::Refused => return,
            // `Mixed` counts as both.
            Answer::Unnamed => {
                self.unnamed |= write.closes() != Closes::All;
                self.unnamed_stops += write.closing();
                self.unanswered |= crossed;
                return;
            }
            // A symbol-wide request could still take a stop that did arrive.
            Answer::Lost => {
                self.unnamed_stops += write.closing();
                self.unanswered = true;
                return;
            }
        };
        let known = write.only_on(&self.symbol);
        for id in ids {
            let stray = Stray {
                id: id.clone(),
                closes: write.closes(),
                crossed,
            };
            let told = stray.closes != Closes::Mixed || store.order(id).is_some();
            match known && told {
                true => self.count(stray, store),
                // A symbol-wide request that has not left yet reaches it, if it is on the symbol.
                false if self.wide && !self.sent && !self.misses && !crossed => {}
                false => self.strays.push(stray),
            }
        }
        self.look(store);
    }

    /// Counts a new order on this symbol: an opening one is cancelled too, any other stays.
    fn count(&mut self, new: Stray, store: &Store) {
        let Stray {
            id,
            closes,
            crossed,
        } = new;
        let closes = match closes {
            Closes::No => false,
            Closes::All => true,
            Closes::Mixed => store.order(&id).is_none_or(|row| closing_row(row, store)),
        };
        self.name(&id);
        if crossed {
            self.crossing.push(id.clone());
        }
        match closes {
            true => self.kept.push(id),
            false => self.covers.push(id),
        }
    }

    /// Notes which of the named orders the venue lists by now.
    fn look(&mut self, store: &Store) {
        // The request the venue has now was made from its rows, and this one had none yet.
        let missed = self.wide && self.misses && self.stage == Stage::Last;
        for mut stray in std::mem::take(&mut self.strays) {
            stray.crossed |= missed;
            match store.order(&stray.id) {
                None => self.strays.push(stray),
                Some(row) if row.symbol == self.symbol => self.count(stray, store),
                Some(_) => {}
            }
        }
        self.unlisted.retain(|id| store.order(id).is_none());
        // Once one half of a pair is gone, a venue may list the other under the order's bare ID.
        for at in 0..self.covers.len() {
            let id = &self.covers[at];
            let bare = crate::order_locks::native(id);
            if bare != id
                && store.order(id).is_none()
                && !self.settled.contains(id)
                && !self.covers.iter().any(|own| own == bare)
                && (store.order(bare)).is_some_and(|row| closing_row(row, store))
            {
                self.covers[at] = bare.to_owned();
            }
        }
    }

    /// The open orders nothing here has named: placed by someone else meanwhile, or by an answer that
    /// did not say their ID. With each, whether it can only reduce a position.
    fn others(&self, store: &Store) -> Vec<(String, bool)> {
        let own = |id: &str| {
            let id = crate::order_locks::native(id);
            (self.covers.iter().chain(&self.were)).any(|own| crate::order_locks::native(own) == id)
        };
        open_on(&self.symbol, store)
            .filter(|row| !own(&row.id) && !row.attached_to().is_some_and(own))
            .filter(|row| !self.kept.contains(&row.id))
            .map(|row| (row.id.clone(), closing_row(row, store)))
            .collect()
    }

    /// Whether an order was accepted without an ID, or had no answer, and nothing shows it. A stop
    /// that no answer named may be one of them, and it stays.
    fn unsaid(&mut self, store: &Store) -> bool {
        if self.by_id && self.unnamed_stops > 0 {
            let stops = self.others(store).into_iter().filter(|(_, closes)| *closes);
            self.kept.extend(stops.map(|(id, _)| id));
        }
        let mut found: Vec<&String> = (self.kept.iter())
            .filter(|id| !self.arrived.contains(id))
            .collect();
        found.sort_unstable();
        found.dedup();
        self.unnamed || found.len() < self.unnamed_stops
    }

    /// The last request, or `None` when nothing is left to cancel.
    fn last(&mut self, store: &Store, locks: &OrderLocks) -> Option<Command> {
        let command = self.command;
        self.wide = false;
        if self.look == Look::Seen {
            self.adopt(store);
        } else if self.by_id {
            let new = self.others(store);
            if new.is_empty()
                && self.kept.is_empty()
                && self.unnamed_stops == 0
                && self.strays.iter().all(|own| own.closes == Closes::No)
                && self.crossing.is_empty()
                && !self.placed_since
                && self.look == Look::Never
                && !self.names_more(store)
                && locks.clear_of(&self.symbol)
            {
                self.unanswered |= self.misses && self.unnamed;
                self.wide = true;
                let symbol = self.symbol.clone();
                return Some(Command::CancelSymbolOrders { command, symbol });
            }
            for (id, closes) in new {
                match closes {
                    true => self.kept.push(id),
                    false => self.covers.push(id),
                }
            }
        }
        let (mut ids, given_up): (Vec<_>, Vec<_>) =
            (self.left(store).into_iter()).partition(|id| self.may_ask(id));
        self.doubted.extend(given_up);
        let listed = |id: &String| store.order(id).is_some();
        // One whose row may never come goes in a request of its own.
        if self.needs_row && !self.parts && ids.iter().any(listed) {
            ids.retain(listed);
        }
        ids.sort_by_key(|id| self.stopped_at.contains(id));
        self.asked.clone_from(&ids);
        self.asks.extend(ids.iter().cloned());
        (!ids.is_empty()).then_some(Command::CancelOrders { command, ids })
    }
}

/// Refused, or never sent.
fn not_done(error: &VenueError) -> bool {
    matches!(error.outcome, Some(Outcome::Rejected | Outcome::NotSent))
}

/// A cancel by ID that names the orders it cancelled before it stopped, and no other's result.
fn stopped_partway(error: &VenueError) -> bool {
    error.elements.is_none()
        && (error.partial.as_ref()).is_some_and(|partial| !partial.order_ids.is_empty())
}

/// How a cancel-all ends that cancelled some of its orders and not the last `count`.
fn left_open(count: usize, symbol: &str, mut error: VenueError) -> VenueError {
    let said = unconfirmed_text(count, symbol);
    error
        .venue_message
        .get_or_insert_with(|| error.message.clone().into());
    error.message = said;
    error.outcome = Some(Outcome::Unknown);
    error.cause_code = None;
    error.partial = None;
    error.elements = None;
    error.presents = true;
    error
}

/// What the cancel that named `named` proves about order `id`.
fn result_for(
    id: &str,
    named: &[String],
    result: &Result<String, VenueError>,
) -> Result<String, VenueError> {
    let error = match result {
        Ok(data) => return Ok(data.clone()),
        Err(error) => error,
    };
    let own = |row: &&ElementOutcome| match &row.result {
        ElementResult::Applied {
            target_order_id: Some(own),
            ..
        } => own == id,
        _ => named.get(row.element.index).is_some_and(|own| own == id),
    };
    if stopped_partway(error)
        && (error.partial.as_ref())
            .is_some_and(|partial| partial.order_ids.iter().any(|own| own == id))
    {
        return Ok(String::new());
    }
    let row = (error.elements.as_ref()).and_then(|rows| rows.iter().find(own));
    match row.map(|row| &row.result) {
        Some(result) if cancelled(result) => Ok(String::new()),
        // The whole says it in the venue's fuller words.
        _ if named.len() == 1 => Err(error.clone()),
        Some(
            ElementResult::NotSent { error: Some(own) } | ElementResult::Unknown { error: own },
        ) => Err((**own).clone()),
        Some(ElementResult::NotSent { error: None }) => {
            Err(error.clone().outcome(Outcome::NotSent))
        }
        _ => Err(error.clone()),
    }
}

/// The entry order `id` is an attached leg of. The ID itself says so only where no row names one.
fn entry_of(id: &str, row: Option<&Order>) -> Option<String> {
    if let Some(row) = row.filter(|row| row.parent_id.is_some()) {
        return row.attached_to().map(str::to_owned);
    }
    let native = crate::order_locks::native(id);
    (native != id).then(|| native.to_owned())
}

fn shared(store: &Store, id: &str) -> bool {
    let own = |order: &&Order| order.client_order_id.as_deref() == Some(id);
    store.orders().iter().filter(own).nth(1).is_some()
}

/// The unlisted orders of a cancel that may be the entry `at` belongs to, when it is a
/// stop-loss or take-profit whose entry is not listed either. A link names no order, so there
/// any one that is not known to be another symbol's may be it.
fn may_be_entry_of(
    targets: &[Target],
    at: usize,
    store: &Store,
    family: &impl Fn(&str, Option<&Order>) -> Option<String>,
) -> Vec<usize> {
    let stop = &targets[at];
    let row = store.last_known_order(&stop.id);
    let Some(row) = row.filter(|row| protective(row)) else {
        return Vec::new();
    };
    let linked = family(&stop.id, Some(row)).is_some();
    let may_be = |own: &Target| {
        !own.known
            && (own.family == stop.family
                || linked && (own.symbol.is_empty() || own.symbol == stop.symbol))
    };
    let first = |own: &usize| targets[..*own].iter().all(|t| t.id != targets[*own].id);
    let behind: Vec<usize> = (0..targets.len())
        .filter(|own| may_be(&targets[*own]) && first(own))
        .collect();
    let listed = |id: &str, order: Option<&Order>| {
        !order.is_some_and(protective)
            && family(id, order)
                .as_deref()
                .unwrap_or(crate::order_locks::native(id))
                == stop.family
    };
    let entry_known = || {
        (targets.iter().filter(|own| own.known))
            .any(|own| listed(&own.id, store.last_known_order(&own.id)))
            || (store.orders().iter()).any(|order| listed(&order.id, Some(order)))
    };
    if behind.is_empty() || entry_known() {
        return Vec::new();
    }
    behind
}

/// A part names its entries before the stops and take-profits.
fn entries_first(targets: &[Target], mut part: Vec<usize>, store: &Store) -> Vec<usize> {
    let row = |at: &usize| store.last_known_order(&targets[*at].id);
    part.sort_by_key(|at| row(at).is_some_and(protective));
    part
}

/// `members` by family, in the caller's order.
fn families(targets: &[Target], members: impl Iterator<Item = usize>) -> Vec<Vec<usize>> {
    let mut families: Vec<Vec<usize>> = Vec::new();
    for at in members {
        match families
            .iter_mut()
            .find(|own| targets[own[0]].family == targets[at].family)
        {
            Some(own) => own.push(at),
            None => families.push(vec![at]),
        }
    }
    families
}

/// The next cancel would get the same answer: a rate limit, a login, key or signing problem,
/// or no connection. Any other failure is about its own order.
pub fn stops_the_rest(error: &VenueError) -> bool {
    use crate::signing::SignError;
    matches!(
        error.kind,
        Some(
            ErrorKind::RateLimited
                | ErrorKind::AuthInvalid
                | ErrorKind::AuthExpired
                | ErrorKind::AuthPermission
                | ErrorKind::Network
                | ErrorKind::Timeout
                | ErrorKind::VenueUnavailable
        )
    ) || error.outcome == Some(Outcome::NotSent)
        && [
            SignError::Unavailable,
            SignError::Refused,
            SignError::TimedOut,
            SignError::MissingKey,
            SignError::SigningNotConfigured,
        ]
        .iter()
        .any(|own| error.message == own.to_string())
}

/// The exchange said the order is gone, which is an answer.
fn found_gone(error: &VenueError) -> bool {
    use crate::error::{FILL_UNCONFIRMED, GONE_ORDER_TEXT};
    let said = |text| error.message.contains(text);
    error.presents && (said(GONE_ORDER_TEXT) || said(FILL_UNCONFIRMED))
}

/// The venue read that the order had filled before its cancel, and says so.
fn filled_first(error: &VenueError) -> bool {
    error.presents && error.cause_code == Some(crate::error::ErrorCause::OrderGone)
}

fn held(error: &VenueError) -> bool {
    error.presents && error.message.ends_with(crate::error::CANCEL_HELD)
}

/// A cancelled row says it is another order's than the one `id` has at its index.
fn names_another<'a>(rows: &[ElementOutcome], id: impl Fn(usize) -> Option<&'a str>) -> bool {
    use crate::order_locks::native;
    rows.iter()
        .any(|row| match (&row.result, id(row.element.index)) {
            (
                ElementResult::Applied {
                    target_order_id: Some(own),
                    ..
                },
                Some(id),
            ) => id != own && native(id) != native(own),
            _ => false,
        })
}

fn cancelled(result: &ElementResult) -> bool {
    matches!(
        result,
        ElementResult::Applied { .. } | ElementResult::Placed { .. }
    )
}

/// Why nothing more was sent. An unproven cancel's own text is about that cancel.
fn stop_reason(stop: &VenueError) -> String {
    if stop.outcome != Some(Outcome::Unknown) {
        return stop.message.clone();
    }
    match stop.kind {
        Some(ErrorKind::RateLimited) => "The exchange is limiting requests",
        Some(ErrorKind::AuthInvalid | ErrorKind::AuthExpired | ErrorKind::AuthPermission) => {
            "The exchange didn’t accept the API key"
        }
        _ => "The exchange didn’t confirm an earlier cancel",
    }
    .to_owned()
}

impl Split {
    fn due(&self) -> bool {
        self.running.is_empty() && self.stopped.is_none() && !self.queue.is_empty()
    }

    fn goes_on(&self) -> bool {
        let waits = |cancels: bool| {
            (self.targets.iter()).any(|own| own.busy.is_some_and(|busy| busy.cancels || !cancels))
        };
        match self.stopped {
            None => !self.queue.is_empty() || waits(false),
            // A cancel on its way still ends its order.
            Some(_) => waits(true),
        }
    }

    /// The command another one's order waited for ended; whether this cancel waited for it.
    fn other_ended(
        &mut self,
        command: CommandId,
        named: &[String],
        result: &Result<String, VenueError>,
        answer: &Answer,
    ) -> bool {
        let mut waited = false;
        for at in 0..self.targets.len() {
            let Some(busy) = self.targets[at].busy.filter(|own| own.command == command) else {
                continue;
            };
            waited = true;
            self.targets[at].busy = None;
            // One named twice ends with the first.
            if self.targets[..at]
                .iter()
                .any(|own| own.id == self.targets[at].id)
            {
                continue;
            }
            if busy.cancels {
                match result_for(&self.targets[at].id, named, result) {
                    Ok(data) => {
                        self.done.get_or_insert(data);
                        self.targets[at].ending = Some(Ending::Cancelled);
                    }
                    // The other cancel kept it for its stop; this one does not ask for that.
                    Err(error) if self.without_stop && held(&error) => {
                        self.queue.push_back(vec![at]);
                    }
                    Err(error) if self.targets.len() == 1 => self.shared = Some(error),
                    Err(error) => self.targets[at].ending = Some(self.failed(at, error)),
                }
                continue;
            }
            // An edit of another order of its family, or a cancel of one, says nothing of it;
            // one of its entry may have moved its legs along.
            let target = &mut self.targets[at];
            let is_own = named.contains(&target.id);
            if is_own && let Some(id) = answer.renames() {
                if *id != target.id {
                    let old = std::mem::replace(&mut target.id, id.clone());
                    target.was = Some(old.clone());
                    for own in self.targets.iter_mut().filter(|own| own.id == old) {
                        own.id.clone_from(id);
                    }
                }
            } else if is_own {
                target.hidden = answer.hides();
            } else if let Some(entry) = target.entry.as_ref().filter(|own| named.contains(own)) {
                target.hidden = match answer {
                    Answer::Refused => false,
                    _ => answer.renames().is_none_or(|id| id != entry),
                };
            }
            self.queue.push_back(vec![at]);
        }
        waited
    }

    /// A cancel accepted after an edit is done only when that edit said which order it left, and
    /// the one it replaced is gone.
    fn doubt_edits(&mut self, store: &Store) {
        let open = |id: &str| {
            let row = store.order(id);
            row.is_some_and(|row| row.status == crate::model::OrderStatus::Open)
        };
        for at in 0..self.targets.len() {
            let target = &self.targets[at];
            if matches!(target.ending, Some(Ending::Cancelled))
                && (target.hidden || target.was.as_deref().is_some_and(open))
            {
                let mut doubt = VenueError::new(String::new()).outcome(Outcome::Unknown);
                doubt.message = said(&Why::Changed, &[target]);
                doubt.presents = true;
                self.targets[at].ending = Some(Ending::Failed(Why::Changed, Box::new(doubt)));
            }
        }
    }

    fn waits_for(&self, command: CommandId) -> bool {
        (self.targets.iter()).any(|own| own.busy.is_some_and(|busy| busy.command == command))
    }

    fn next(
        &mut self,
        store: &Store,
        busy: &impl Fn(&str, &str) -> Option<Busy>,
    ) -> Option<Command> {
        while self.running.is_empty() {
            let part = self.queue.pop_front()?;
            for at in part {
                let target = &self.targets[at];
                self.targets[at].busy = busy(&target.id, &target.symbol);
                if self.targets[at].busy.is_none() {
                    self.running.push(at);
                }
            }
        }
        self.loaded = store.loaded().orders;
        for at in &self.running {
            let target = &mut self.targets[*at];
            target.known = target.acknowledged || store.last_known_order(&target.id).is_some();
            target.shared = shared(store, &target.id);
        }
        let part = self.running.iter().map(|at| &self.targets[*at]);
        Some(match self.named {
            None => {
                let ids = part.map(|target| target.id.clone()).collect();
                let command = self.command;
                match self.without_stop {
                    true => Command::CancelOrdersWithoutStop { command, ids },
                    false => Command::CancelOrders { command, ids },
                }
            }
            Some(own_orders) => Command::CancelOrdersWithSymbols {
                command: self.command,
                orders: part
                    .map(|target| CancelOrderRef {
                        id: target.id.clone(),
                        symbol: target.symbol.clone(),
                    })
                    .collect(),
                own_orders,
            },
        })
    }

    /// Takes each stop out of the queue whose possible entry ended any other way than by a cancel
    /// the venue accepted: that entry may have filled, and the stop then protects a position.
    fn keep_stops(&mut self) {
        let queued: Vec<usize> = self.queue.iter().flatten().copied().collect();
        for at in queued {
            let may_have_filled = self.targets[at].behind.iter().any(|own| {
                let own = &self.targets[*own];
                own.gone || matches!(own.ending, Some(Ending::Failed(..)))
            });
            if may_have_filled {
                let kept = VenueError::new(HELD_LEG).outcome(Outcome::NotSent);
                self.targets[at].ending = Some(self.failed(at, kept));
                for part in &mut self.queue {
                    part.retain(|own| *own != at);
                }
            }
        }
        self.queue.retain(|part| !part.is_empty());
    }

    /// The venue had the whole request at once and gave every order's own result itself.
    fn answers_whole(&self, result: &Result<String, VenueError>) -> bool {
        let id = |at: &usize| &*self.targets[*at].id;
        self.running.len() == self.targets.len()
            && !(self.targets.iter()).any(|own| own.hidden || own.was.is_some())
            && match result {
                Ok(_) => true,
                Err(error) => error.elements.as_ref().is_some_and(|rows| {
                    let unsent = |row: &ElementOutcome| {
                        matches!(row.result, ElementResult::NotSent { error: None })
                    };
                    let unproven =
                        |row: &ElementOutcome| matches!(row.result, ElementResult::Unknown { .. });
                    rows.len() == self.targets.len()
                        && (rows.iter()).all(|row| row.element.index < self.targets.len())
                        && !names_another(rows, |index| self.running.get(index).map(id))
                        && !rows.iter().any(unsent)
                        && (error.outcome == Some(Outcome::Unknown) || !rows.iter().any(unproven))
                }),
            }
    }

    /// A row's index is its order's place in the part.
    fn in_callers_order(&self, mut error: VenueError) -> VenueError {
        let caller = |index: usize| self.running.get(index).copied().unwrap_or(index);
        if let Some(rows) = &mut error.elements {
            for row in &mut rows.0 {
                row.element.index = caller(row.element.index);
            }
            rows.0.sort_by_key(|row| row.element.index);
        }
        if let Some(partial) = &mut error.partial {
            let failed = |row: &&ElementOutcome| !cancelled(&row.result);
            partial.failed_index = (error.elements.as_ref())
                .and_then(|rows| rows.iter().find(failed))
                .map(|row| row.element.index);
        }
        error
    }

    fn settle(&mut self, result: Result<String, VenueError>) {
        let part = std::mem::take(&mut self.running);
        let mut error = match result {
            Ok(data) => {
                self.done = Some(data);
                for at in part {
                    self.targets[at].ending = Some(Ending::Cancelled);
                }
                return;
            }
            Err(error) => error,
        };
        let rows = error.elements.take();
        let mut rows = rows.map_or_else(Vec::new, |rows| rows.0);
        let id = |index: usize| part.get(index).map(|at| &*self.targets[*at].id);
        if names_another(&rows, id) {
            // Rows that are not their orders' own prove nothing about any order.
            rows.clear();
            error.outcome = Some(Outcome::Unknown);
        }
        // A venue that cancelled one order of the part is up: the failure is its row's own.
        let up = rows.iter().any(|row| cancelled(&row.result));
        let account = |error: &VenueError| {
            stops_the_rest(error) && !(up && error.kind == Some(ErrorKind::VenueUnavailable))
        };
        let stops = if account(&error) {
            Some(error.clone())
        } else {
            rows.iter().find_map(|row| match &row.result {
                ElementResult::NotSent { error: Some(own) }
                | ElementResult::Unknown { error: own }
                    if account(own) =>
                {
                    Some((**own).clone())
                }
                _ => None,
            })
        };
        let stops = stops.or_else(|| {
            let unclear = |error: &VenueError| !found_gone(error);
            let row = rows.iter().find_map(|row| match &row.result {
                ElementResult::Unknown { error: own } if unclear(own) => Some((**own).clone()),
                _ => None,
            });
            let whole = rows.is_empty() && error.outcome == Some(Outcome::Unknown);
            let whole = (whole && unclear(&error)).then(|| error.clone());
            row.or(whole).filter(|_| self.halts_unclear)
        });
        if self.parts && error.outcome == Some(Outcome::NotSent) && stops.is_none() {
            // Nothing went out, so the refusal may be about any one of them.
            let mut families = families(&self.targets, part.iter().copied());
            if families.len() > 1 && !self.halves {
                for family in families.into_iter().rev() {
                    self.queue.push_front(family);
                }
                return;
            }
            // Halves find it in a few steps and keep the others together: alone, each of fifty
            // would wait for the answer to the one before it.
            if families.len() > 1 {
                let second = families.split_off(families.len().div_ceil(2));
                self.queue.push_front(second.concat());
                self.queue.push_front(families.concat());
                return;
            }
        }
        let again = if self.parts && stops.is_none() {
            self.never_begun(&part, &rows)
        } else {
            Vec::new()
        };
        error.partial = None;
        let reported = !rows.is_empty();
        // Rows after the part's own are what the venue did besides, for an order it cancelled.
        let own = part.len();
        let (rows, beside): (Vec<_>, Vec<_>) =
            (rows.into_iter()).partition(|row| row.element.index < own);
        let same = |own: &VenueError, row: &ElementOutcome| match &row.result {
            ElementResult::Unknown { error } => error.message == own.message,
            _ => false,
        };
        let mut left = beside.iter().filter_map(|row| match &row.result {
            // How the order itself ended already says it.
            ElementResult::Unknown { error: own } if rows.iter().any(|row| same(own, row)) => None,
            ElementResult::Unknown { error: own } if own.presents => Some((**own).clone()),
            result if !cancelled(result) => Some(error.clone()),
            _ => None,
        });
        if let Some(own) = left.next() {
            self.asides.push(own);
        } else if !rows.is_empty() && rows.iter().all(|row| cancelled(&row.result)) {
            self.asides.push(error.clone());
        }
        for row in rows {
            let at = part.get(row.element.index);
            let Some(at) = at.filter(|at| !again.contains(at)) else {
                continue;
            };
            let ending = match row.result {
                result if cancelled(&result) => Ending::Cancelled,
                // The exchange said this order is gone, so it is not told as maybe still open.
                ElementResult::Unknown { error: own } if found_gone(&own) => {
                    Ending::Failed(Why::Gone(own.message.clone()), own)
                }
                ElementResult::NotSent { error: Some(own) } if held(&own) => {
                    Ending::Failed(Why::Held(own.message.clone()), own)
                }
                ElementResult::NotSent { error: Some(own) } if filled_first(&own) => {
                    Ending::Failed(Why::Gone(own.message.clone()), own)
                }
                ElementResult::NotSent { error: Some(own) }
                | ElementResult::Unknown { error: own } => self.failed(*at, *own),
                ElementResult::NotSent { error: None } => {
                    let mut cause = error.clone().outcome(Outcome::NotSent);
                    if let Some(stop) = &stops {
                        cause.message = stop_reason(stop);
                    }
                    self.failed(*at, cause)
                }
                _ => continue,
            };
            self.targets[*at].ending = Some(ending);
        }
        // A leg that is part of a row's order ends with it. Any other order without a row is
        // unproven, or ends like the whole part when that has none.
        for at in &part {
            if self.targets[*at].ending.is_some() || again.contains(at) {
                continue;
            }
            let ending = match part
                .iter()
                .map(|own| &self.targets[*own])
                .find(|own| {
                    crate::order_locks::native(&own.id)
                        == crate::order_locks::native(&self.targets[*at].id)
                        && own.ending.is_some()
                })
                .and_then(|own| own.ending.as_ref())
            {
                Some(Ending::Cancelled) => Ending::Cancelled,
                // A fill may have armed the leg of an order found gone.
                Some(Ending::Failed(Why::Gone(_), own)) => self.failed(*at, (**own).clone()),
                Some(Ending::Failed(why, own)) => Ending::Failed(why.clone(), own.clone()),
                None if reported => self.failed(*at, error.clone().outcome(Outcome::Unknown)),
                None => self.failed(*at, error.clone()),
            };
            self.targets[*at].ending = Some(ending);
        }
        self.stopped = stops;
        if !again.is_empty() {
            self.queue.push_front(again);
        }
    }

    /// The orders of a failed part its venue sent nothing for, having given up at an earlier
    /// one: they still get their turn, unless their own entry's cancel failed. None when it
    /// began none, so each try gets further.
    fn never_begun(&self, part: &[usize], rows: &[ElementOutcome]) -> Vec<usize> {
        let row = |at: usize| {
            let own = part.iter().position(|own| *own == at);
            rows.iter().find(|row| Some(row.element.index) == own)
        };
        let unsent = |at: usize| {
            row(at).is_some_and(|row| matches!(row.result, ElementResult::NotSent { error: None }))
        };
        if part.iter().all(|at| row(*at).is_none() || unsent(*at)) {
            return Vec::new();
        }
        families(&self.targets, part.iter().copied())
            .into_iter()
            .filter(|family| {
                let mut own = family.iter().filter_map(|at| Some((*at, row(*at)?)));
                own.all(|(at, row)| unsent(at) || cancelled(&row.result))
            })
            .flatten()
            .filter(|at| unsent(*at))
            .collect()
    }

    /// A part whose gone orders are read as far as they will be: `error` has a row for each
    /// order of the part.
    #[cfg(feature = "gone-orders")]
    fn settle_proven(&mut self, result: Result<String, VenueError>) {
        for at in &self.running {
            self.targets[*at].gone = true;
        }
        let error = match result {
            Ok(data) => return self.settle(Ok(data)),
            Err(error) => error,
        };
        let part = std::mem::take(&mut self.running);
        let rows = error.elements.map_or_else(Vec::new, |rows| rows.0);
        for (at, row) in part.iter().zip(rows) {
            self.targets[*at].ending = Some(match row.result {
                ElementResult::NotSent { error: Some(own) }
                | ElementResult::Unknown { error: own }
                    if found_gone(&own) || filled_first(&own) =>
                {
                    Ending::Failed(Why::Gone(own.message.clone()), own)
                }
                // Doubted, and no read proved it gone.
                ElementResult::NotSent { error: Some(own) }
                | ElementResult::Unknown { error: own } => self.failed(*at, *own),
                _ => Ending::Cancelled,
            });
        }
        // A leg without an order of its own went only if its entry did, unfilled: any fill may
        // have armed it, so one that isn't proven gone may still be open.
        for at in &part {
            let target = &self.targets[*at];
            let entry = part.iter().map(|own| &self.targets[*own]).find(|own| {
                own.id != target.id && crate::order_locks::native(&target.id) == own.id
            });
            let unproven_leg = match &target.ending {
                Some(Ending::Failed(_, own)) => {
                    entry.is_some() && own.outcome == Some(Outcome::Unknown)
                }
                _ => matches!(
                    entry.and_then(|own| own.ending.as_ref()),
                    Some(Ending::Failed(..))
                ),
            };
            if unproven_leg {
                let unproven = VenueError::new(crate::error::GONE_ORDER_TEXT);
                let ending = self.failed(*at, unproven.outcome(Outcome::Unknown));
                self.targets[*at].ending = Some(ending);
            }
        }
    }

    /// `error` in words that name the order. Only a refusal or an unsent cancel is definite.
    fn failed(&self, at: usize, mut error: VenueError) -> Ending {
        error.elements = None;
        let why = match error.outcome {
            Some(Outcome::NotSent) if error.message == PART_FILLED_LEG => {
                Why::Held(kept_leg(&self.targets[at].id, PART_FILLED_LEG))
            }
            Some(Outcome::NotSent) if !self.targets[at].known && !stops_the_rest(&error) => {
                match self.targets[at].shared {
                    true => Why::Shared(self.targets[at].id.clone()),
                    false => Why::Missing {
                        loaded: self.loaded,
                    },
                }
            }
            Some(Outcome::NotSent) => Why::NotSent(error.message.clone()),
            Some(Outcome::Rejected) => Why::Refused(error.message.clone()),
            Some(Outcome::Unknown) | None => Why::Unconfirmed,
        };
        if why == Why::Unconfirmed {
            error.outcome = Some(Outcome::Unknown);
            error
                .venue_message
                .get_or_insert_with(|| error.message.clone().into());
        }
        error.message = said(&why, &[&self.targets[at]]);
        error.presents = true;
        Ending::Failed(why, Box::new(error))
    }

    fn join(mut self) -> Result<String, VenueError> {
        if let Some(error) = self.shared {
            return Err(error);
        }
        let mut unsent: Vec<usize> = std::mem::take(&mut self.queue)
            .into_iter()
            .flatten()
            .collect();
        // It stopped before these had their turn: their edit is still under way.
        unsent.extend((0..self.targets.len()).filter(|at| {
            let own = &self.targets[*at];
            own.busy.is_some() && own.ending.is_none()
        }));
        if let Some(stop) = &self.stopped {
            let mut cause = VenueError::new(stop_reason(stop)).outcome(Outcome::NotSent);
            cause.kind = stop.kind;
            cause.retry_after_ms = stop.retry_after_ms;
            for at in unsent {
                let ending = if self.targets[at].known {
                    self.failed(at, cause.clone())
                } else {
                    let missing = VenueError::new(String::new()).outcome(Outcome::NotSent);
                    self.failed(at, missing)
                };
                self.targets[at].ending = Some(ending);
            }
        }
        for at in 1..self.targets.len() {
            if self.targets[at].ending.is_none() {
                let mut own = self.targets[..at].iter();
                self.targets[at].ending = own
                    .find(|own| own.id == self.targets[at].id)
                    .and_then(|own| own.ending.clone());
            }
        }
        let mut failed: Vec<&VenueError> = Vec::new();
        let mut texts: Vec<(&Why, Vec<&Target>)> = Vec::new();
        let mut elements = Vec::new();
        for (index, target) in self.targets.iter().enumerate() {
            let result = match &target.ending {
                Some(Ending::Failed(why, error)) => {
                    failed.push(error);
                    let missing = matches!(why, Why::Missing { .. });
                    match texts.iter_mut().find(|(own, rows)| {
                        *own == why && (missing || rows[0].symbol == target.symbol)
                    }) {
                        Some((_, rows)) => rows.push(target),
                        None => texts.push((why, vec![target])),
                    }
                    if error.outcome == Some(Outcome::Unknown) {
                        ElementResult::Unknown {
                            error: error.clone(),
                        }
                    } else {
                        ElementResult::NotSent {
                            error: Some(error.clone()),
                        }
                    }
                }
                _ => ElementResult::Applied {
                    effect: AppliedEffect::Cancel,
                    target_order_id: Some(target.id.clone()),
                    position_key: None,
                },
            };
            elements.push(ElementOutcome {
                element: Element {
                    index,
                    client_order_id: None,
                    role: None,
                },
                result,
            });
        }
        let asides = std::mem::take(&mut self.asides);
        let Some(first) = failed.first().copied().or(asides.first()) else {
            return Ok(self.done.unwrap_or_default());
        };
        let same = |read: fn(&VenueError) -> Option<Outcome>| {
            failed.iter().all(|error| read(error) == read(first))
        };
        let mut every = failed.iter().copied().chain(&asides);
        let outcome = if every.any(|e| e.outcome == Some(Outcome::Unknown)) {
            Some(Outcome::Unknown)
        } else if failed.len() == self.targets.len() && same(|error| error.outcome) {
            first.outcome
        } else {
            // Some cancelled and some not, each one proven: a partial result.
            None
        };
        let mut whole = self.stopped.as_ref().unwrap_or(first).clone();
        if whole.venue_message.is_none() {
            whole.venue_message = first.venue_message.clone();
        }
        // An expected refusal is one only when it is the whole answer.
        if outcome != Some(Outcome::Rejected) {
            whole.cause_code = whole.cause_code.filter(|cause| !cause.expected_refusal());
        }
        if self.stopped.is_none() && failed.iter().any(|error| error.kind != first.kind) {
            whole.kind = None;
        }
        if failed
            .iter()
            .any(|error| error.cause_code != first.cause_code)
        {
            whole.cause_code = None;
        }
        // Refused as a whole before anything was sent: the reason alone says it.
        let whole_reason = texts.iter().all(|(why, _)| matches!(why, Why::NotSent(_)))
            && self.stopped.is_some()
            && outcome == Some(Outcome::NotSent);
        if !whole_reason {
            whole.message = texts
                .iter()
                .map(|(why, rows)| said(why, rows))
                .chain(asides.iter().map(|error| error.message.clone()))
                .map(|text| text.trim_end_matches('.').to_owned() + ".")
                .collect::<Vec<_>>()
                .join(" ");
        }
        whole.presents = true;
        whole.outcome = outcome;
        whole.partial = Some(Box::new(Partial {
            order_ids: Vec::new(),
            total: Some(self.targets.len()),
            failed_index: elements
                .iter()
                .find(|row| !matches!(row.result, ElementResult::Applied { .. }))
                .map(|row| row.element.index),
        }));
        whole.elements = Some(Box::new(ElementOutcomes(elements)));
        Err(whole)
    }
}

/// How many order IDs one sentence lists.
const LISTED: usize = 3;

/// `count` orders on `symbol` (empty: unknown) as a sentence names them, and their pronoun.
fn theirs(count: usize, symbol: &str) -> (String, &'static str) {
    let symbol = match symbol {
        "" => String::new(),
        symbol => format!("{symbol} "),
    };
    if count == 1 {
        (format!("your {symbol}order"), "it")
    } else {
        (format!("{count} of your {symbol}orders"), "they")
    }
}

fn unconfirmed_text(count: usize, symbol: &str) -> String {
    let (theirs, they) = theirs(count, symbol);
    format!(
        "We couldn’t confirm the cancel of {theirs}, so {they} may still be open. Check your open orders and fills before trying again."
    )
}

fn said(why: &Why, rows: &[&Target]) -> String {
    let count = rows.len();
    let (theirs, they) = theirs(count, &rows[0].symbol);
    match why {
        Why::Refused(reason) => with_detail(
            &format!("The cancel of {theirs} was refused, so {they} may still be open"),
            reason,
        ),
        Why::NotSent(reason) => with_detail(
            &format!("The cancel of {theirs} was not sent, so {they} may still be open"),
            reason,
        ),
        Why::Gone(text) | Why::Held(text) => text.clone(),
        Why::Changed if count == 1 => "This order’s change hasn’t been confirmed, so it may still be open. Check your open orders.".to_owned(),
        Why::Changed => format!(
            "The changes of {theirs} haven’t been confirmed, so {they} may still be open. Check your open orders."
        ),
        Why::Unconfirmed => unconfirmed_text(count, &rows[0].symbol),
        Why::Shared(id) => format!(
            "More than one open order has the client ID {id}, so nothing was sent for it. Use the order in Open Orders."
        ),
        Why::Missing { loaded } => {
            let mut ids: Vec<&str> = rows.iter().take(LISTED).map(|row| &*row.id).collect();
            let more = format!("{} more", count.saturating_sub(LISTED));
            if count > LISTED {
                ids.push(&more);
            }
            let ids = ids.join(", ");
            match (loaded, count) {
                (true, 1) => format!(
                    "Order {ids} isn’t in your open orders list, so nothing was sent for it."
                ),
                (true, _) => format!(
                    "{count} orders aren’t in your open orders list, so nothing was sent for them: {ids}."
                ),
                (false, 1) => format!(
                    "Order {ids} isn’t in your open orders list, which is still loading, so nothing was sent for it. Try again in a moment."
                ),
                (false, _) => format!(
                    "{count} orders aren’t in your open orders list, which is still loading, so nothing was sent for them: {ids}. Try again in a moment."
                ),
            }
        }
    }
}

#[cfg(test)]
#[path = "cancel_split_tests.rs"]
mod tests;
