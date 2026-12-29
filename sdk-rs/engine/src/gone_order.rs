//! A plain cancel the venue answers "no such order" proves only that the order is not open:
//! it may have filled. The engine holds that command's success until the venue's own status
//! of each such order says which, so no caller places a filled order again (TEAL-1262).
//!
//! The venue names the gone orders with [`Cx::cancel_found_gone`] before it completes the
//! command, and answers [`crate::Venue::read_gone_order`] through [`Cx::gone_order_read`].
//! Reads go out one at a time per engine, inside one bound per command.
use crate::engine::CoreCx;
use crate::error::{GONE_ORDER_TEXT, Outcome, VenueError, already_filled, closed_unconfirmed};
use crate::model::Order;
use crate::store::Store;
use crate::write_plan::{AppliedEffect, Element, ElementOutcome, ElementOutcomes, ElementResult};
use crate::{CommandId, Cx};

/// The longest a cancel waits for the status of the orders it found gone.
pub const GONE_BOUND_MS: f64 = 5_000.;
const RETRY_MS: f64 = 400.;

/// How an order that is no longer open ended.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OrderEnd {
    /// Cancelled, expired or refused by the venue. Part of it may have filled first.
    Cancelled,
    /// Filled whole, with `(filled, size)` when the venue's row gives matching ones.
    Filled(Option<(f64, f64)>),
    /// A trigger order that fired: nothing says what its execution filled.
    Triggered,
}

impl OrderEnd {
    /// Filled, naming the amounts only when they show the whole order filled.
    pub fn filled(filled: f64, size: f64) -> Self {
        let whole = filled.is_finite() && size > 0. && filled >= size;
        Self::Filled(whole.then_some((filled, size)))
    }

    /// What an entry's end proves of a leg attached to it, given the fill its row shows. A
    /// leg goes with an entry cancelled unfilled; any fill may have armed it on the position.
    pub fn of_attached(self, entry_filled: Option<f64>) -> Option<Self> {
        (self == Self::Cancelled && entry_filled == Some(0.)).then_some(self)
    }
}

/// One status read the engine asks the venue for.
#[derive(Clone, Debug)]
pub struct GoneRead {
    /// Names this exact read in [`Cx::gone_order_read`].
    pub token: u64,
    pub id: String,
    pub symbol: String,
    /// The order's row when the cancel found it gone, else as it was when the cancel was sent.
    pub order: Option<Box<Order>>,
    /// The venue's answer did not say the order is gone ([`Cx::cancel_doubted`]): only a read
    /// that does not show it open may answer an end.
    pub doubted: bool,
}

/// An order a cancel names. A fill can take its row before the cancel is answered, so what
/// the store held is kept from when the cancel was sent.
struct Named {
    id: String,
    symbol: String,
    order: Option<Box<Order>>,
}

impl Named {
    /// `symbol` is the caller's, for an order the store holds no row of.
    fn new(store: &Store, id: String, symbol: String) -> Self {
        let order = store.order(&id).or_else(|| store.lost_order(&id)).cloned();
        Self {
            symbol: order.as_ref().map_or(symbol, |order| order.symbol.clone()),
            order: order.map(Box::new),
            id,
        }
    }
}

/// A plain cancel in progress.
struct Cancel {
    command: CommandId,
    /// A symbol's cancel-all: that symbol, for an order nothing else names one for.
    symbol: String,
    /// The orders it names, in its caller's order; none for a cancel-all, until its venue
    /// lists them.
    ids: Option<Vec<Named>>,
}

struct Row {
    id: String,
    symbol: String,
    order: Option<Box<Order>>,
    end: Option<OrderEnd>,
    /// What to report while nothing proves an end the venue's answer did not claim.
    doubt: Option<Box<VenueError>>,
    not_before: f64,
}

struct Hold {
    command: CommandId,
    /// The success to publish once every row is proven cancelled; none while the
    /// venue still works on the command.
    result: Option<String>,
    deadline: f64,
    rows: Vec<Row>,
}

/// Gone orders by command, and the one read in flight.
#[derive(Default)]
pub(crate) struct GoneOrders {
    targets: Vec<Cancel>,
    holds: Vec<Hold>,
    /// The read in flight: its token, command and row.
    reading: Option<(u64, CommandId, usize)>,
    tokens: u64,
}

pub(crate) enum Step {
    Read(GoneRead),
    /// Nothing to send before this time.
    Wait(f64),
    Idle,
}

impl GoneOrders {
    /// Only a command registered here is a plain cancel, whose success the engine may hold.
    fn targets(&mut self, cancel: Cancel) {
        self.targets.retain(|held| held.command != cancel.command);
        self.targets.push(cancel);
    }

    fn list(&mut self, command: CommandId, ids: Vec<Named>) {
        if let Some(cancel) = self.targets.iter_mut().find(|held| held.command == command) {
            cancel.ids = Some(ids);
        }
    }

    /// The command ended without a hold: drop what it named.
    pub(crate) fn forget(&mut self, command: CommandId) {
        self.targets.retain(|held| held.command != command);
        self.holds
            .retain(|hold| hold.command != command || hold.result.is_some());
    }

    /// Whether the command named a gone order and is still at the venue.
    #[cfg(feature = "cancel-split")]
    pub(crate) fn found(&self, command: CommandId) -> bool {
        let mut open = self.holds.iter().filter(|hold| hold.result.is_none());
        open.any(|hold| hold.command == command)
    }

    /// Takes the command's success when it named gone orders. `Err` returns it to publish.
    pub(crate) fn hold(
        &mut self,
        command: CommandId,
        result: String,
        deadline: f64,
    ) -> Result<(), String> {
        let Some(hold) = self
            .holds
            .iter_mut()
            .find(|hold| hold.command == command && hold.result.is_none())
        else {
            return Err(result);
        };
        hold.result = Some(result);
        hold.deadline = deadline;
        Ok(())
    }

    /// The next read to send at `now`, marking it in flight.
    pub(crate) fn step(&mut self, now: f64) -> Step {
        let active = || self.holds.iter().filter(|hold| hold.result.is_some());
        let Some(bound) = active().map(|hold| hold.deadline).min_by(f64::total_cmp) else {
            return Step::Idle;
        };
        if self.reading.is_some() {
            return Step::Wait(bound);
        }
        let mut next = bound;
        for hold in self.holds.iter().filter(|hold| hold.result.is_some()) {
            for (index, row) in hold.rows.iter().enumerate() {
                if row.end.is_some() {
                    continue;
                }
                if row.not_before > now {
                    next = next.min(row.not_before);
                    continue;
                }
                self.tokens += 1;
                self.reading = Some((self.tokens, hold.command, index));
                return Step::Read(GoneRead {
                    token: self.tokens,
                    id: row.id.clone(),
                    symbol: row.symbol.clone(),
                    order: row.order.clone(),
                    doubted: row.doubt.is_some(),
                });
            }
        }
        Step::Wait(next)
    }

    /// Commands whose rows are all known, or whose bound has passed.
    fn take_settled(&mut self, now: f64) -> Vec<(Hold, Option<Vec<Named>>)> {
        let mut settled = Vec::new();
        let mut index = 0;
        while index < self.holds.len() {
            let hold = &self.holds[index];
            let ended = hold.result.is_some()
                && (hold.deadline <= now || hold.rows.iter().all(|row| row.end.is_some()));
            if !ended {
                index += 1;
                continue;
            }
            let hold = self.holds.remove(index);
            if self
                .reading
                .is_some_and(|(_, command, _)| command == hold.command)
            {
                self.reading = None;
            }
            let at = (self.targets.iter()).position(|held| held.command == hold.command);
            settled.push((hold, at.and_then(|at| self.targets.swap_remove(at).ids)));
        }
        settled
    }
}

/// The command's result once its gone orders are settled as far as they will be.
fn verdict(hold: Hold, targets: Option<Vec<Named>>) -> Result<String, VenueError> {
    let mut failures: Vec<(String, VenueError)> = Vec::new();
    for row in &hold.rows {
        let error = match row.end {
            Some(OrderEnd::Cancelled) => continue,
            Some(OrderEnd::Filled(amount)) => already_filled(&row.symbol, amount),
            Some(OrderEnd::Triggered) => closed_unconfirmed(&row.symbol, GONE_ORDER_TEXT, true),
            None => match &row.doubt {
                Some(doubt) => (**doubt).clone(),
                None => closed_unconfirmed(&row.symbol, GONE_ORDER_TEXT, false),
            },
        };
        failures.push((row.id.clone(), error));
    }
    let Some(mut whole) = failures
        .iter()
        // An unconfirmed fill outranks a known one.
        .max_by_key(|(_, error)| error.outcome == Some(Outcome::Unknown))
        .map(|(_, error)| error.clone())
    else {
        return Ok(hold.result.unwrap_or_default());
    };
    let mut messages: Vec<&str> = Vec::new();
    for (_, error) in &failures {
        if !messages.contains(&error.message.as_str()) {
            messages.push(&error.message);
        }
    }
    whole.message = messages.join(" ");
    // Only a command that cancelled nothing is a plain refusal; without the caller's list
    // (a cancel-all) nothing says the rest were not cancelled.
    let all_filled = targets.as_ref().is_some_and(|ids| {
        ids.iter()
            .all(|named| failures.iter().any(|(failed, _)| *failed == named.id))
    });
    if !all_filled {
        whole.outcome = Some(Outcome::Unknown);
        whole.cause_code = None;
    }
    if let Some(ids) = targets {
        let rows = ids
            .into_iter()
            .enumerate()
            .map(|(index, Named { id, .. })| {
                let failed = failures.iter().find(|(failed, _)| *failed == id);
                let result = match failed.map(|(_, error)| Box::new(error.clone())) {
                    Some(error) if error.outcome == Some(Outcome::Unknown) => {
                        ElementResult::Unknown { error }
                    }
                    Some(error) => ElementResult::NotSent { error: Some(error) },
                    None => ElementResult::Applied {
                        effect: AppliedEffect::Cancel,
                        target_order_id: Some(id),
                        position_key: None,
                    },
                };
                ElementOutcome {
                    element: Element {
                        index,
                        client_order_id: None,
                        role: None,
                    },
                    result,
                }
            });
        whole.elements = Some(Box::new(ElementOutcomes(rows.collect())));
    }
    Err(whole)
}

impl<P> Cx<'_, P> {
    /// The venue answered this plain cancel that `id` is not open, without saying it was
    /// cancelled. Call before completing the command; its success then waits for the order's
    /// status. `end` is what the answer itself proves, and then nothing is read; a venue that
    /// reads the order for its own work may call again with it.
    /// Ignored unless the command is a plain cancel: an edit or a stop move that cancels
    /// settles its own.
    #[inline]
    pub fn cancel_found_gone(&mut self, command: CommandId, id: &str, end: Option<OrderEnd>) {
        let order = self.kept_order(id);
        self.core().cancel_found_gone(command, id, end, None, order);
    }

    /// The venue refused this plain cancel in words that may mean `id` is gone. Only a read
    /// can make its success true, and `error` is reported when none does. False, and nothing
    /// is held, unless the command is a plain cancel.
    #[inline]
    pub fn cancel_doubted(&mut self, command: CommandId, id: &str, error: VenueError) -> bool {
        let order = self.kept_order(id);
        self.core()
            .cancel_found_gone(command, id, None, Some(Box::new(error)), order)
    }

    fn kept_order(&self, id: &str) -> Option<Order> {
        let order = self.store.order(id).or_else(|| self.store.lost_order(id));
        order.cloned()
    }

    /// The orders a cancel-all sent cancels for, so a gone one is told apart from the rest.
    /// A cancel naming its ids needs no call.
    #[inline]
    pub fn cancel_targets(&mut self, command: CommandId, ids: Vec<String>) {
        let ids = ids
            .into_iter()
            .map(|id| Named::new(self.store, id, String::new()))
            .collect();
        self.gone_orders().list(command, ids);
    }

    /// Notes a plain cancel as it is dispatched: its orders and the symbols its caller gave,
    /// or none for a cancel-all, with that one's `symbol` if it has one.
    #[inline]
    pub(crate) fn plain_cancel(
        &mut self,
        command: CommandId,
        symbol: String,
        ids: Option<Vec<(String, String)>>,
    ) {
        let named = |(id, symbol)| Named::new(self.store, id, symbol);
        let ids = ids.map(|ids| ids.into_iter().map(named).collect());
        self.gone_orders().targets(Cancel {
            command,
            symbol,
            ids,
        });
    }

    /// Whether this plain cancel's caller asked for `id`: it named it, or named nothing.
    #[inline]
    pub fn cancel_asked_for(&mut self, command: CommandId, id: &str) -> bool {
        let mut cancels = self.gone_orders().targets.iter();
        let Some(cancel) = cancels.find(|held| held.command == command) else {
            return false;
        };
        (cancel.ids.as_ref()).is_none_or(|ids| ids.iter().any(|named| named.id == id))
    }

    /// Whether the read is still waited for, so a venue that needs a second request sends it.
    #[inline]
    pub fn gone_order_waits(&mut self, token: u64) -> bool {
        (self.gone_orders().reading).is_some_and(|(read, ..)| read == token)
    }

    /// The answer to [`crate::Venue::read_gone_order`]: how the order ended, or `None` when
    /// the read failed or does not say, which is asked again inside the bound.
    #[inline]
    pub fn gone_order_read(&mut self, token: u64, end: Option<OrderEnd>) {
        self.core().gone_order_read(token, end)
    }
}

impl CoreCx<'_> {
    #[inline(never)]
    fn cancel_found_gone(
        &mut self,
        command: CommandId,
        id: &str,
        end: Option<OrderEnd>,
        doubt: Option<Box<VenueError>>,
        order: Option<Order>,
    ) -> bool {
        let gone = self.gone_orders();
        let Some(cancel) = gone.targets.iter().find(|held| held.command == command) else {
            return false;
        };
        let named = cancel.ids.iter().flatten().find(|named| named.id == id);
        let row = Row {
            id: id.to_owned(),
            symbol: match (&order, named) {
                (Some(order), _) => order.symbol.clone(),
                (None, Some(named)) if !named.symbol.is_empty() => named.symbol.clone(),
                _ => cancel.symbol.clone(),
            },
            order: (order.map(Box::new)).or_else(|| named.and_then(|named| named.order.clone())),
            end,
            doubt,
            not_before: 0.,
        };
        match gone.holds.iter_mut().find(|hold| hold.command == command) {
            Some(hold) => match hold.rows.iter_mut().find(|held| held.id == row.id) {
                Some(held) => held.end = held.end.or(row.end),
                None => hold.rows.push(row),
            },
            None => gone.holds.push(Hold {
                command,
                result: None,
                deadline: 0.,
                rows: vec![row],
            }),
        }
        true
    }

    #[inline(never)]
    fn gone_order_read(&mut self, token: u64, end: Option<OrderEnd>) {
        let now = self.now;
        let gone = self.gone_orders();
        let Some((_, command, index)) = gone.reading.filter(|(read, ..)| *read == token) else {
            return;
        };
        gone.reading = None;
        if let Some(row) = gone
            .holds
            .iter_mut()
            .find(|hold| hold.command == command)
            .and_then(|hold| hold.rows.get_mut(index))
        {
            row.end = end;
            row.not_before = now + RETRY_MS;
        }
    }

    /// Publish every held cancel whose orders are settled.
    #[inline(never)]
    pub(crate) fn settle_gone_orders(&mut self) {
        let now = self.now;
        for (hold, targets) in self.gone_orders().take_settled(now) {
            let command = hold.command;
            self.publish_gone_cancel(command, verdict(hold, targets));
        }
    }
}

#[cfg(test)]
#[path = "gone_order_tests.rs"]
mod tests;
