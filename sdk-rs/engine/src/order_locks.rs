//! Admission for adapters that prepare replacements before dispatching writes.
use crate::model::{Order, OrderSide, OrderStatus, OrderType, PlaceOrderOpts};
use crate::{Command, CommandId, Store};
use std::collections::HashMap;

#[derive(Default)]
pub(crate) struct OrderLocks {
    active: Vec<(CommandId, Scope)>,
    /// Deferred cancel-all commands (ID and symbol) and the caller-wait receipt
    /// each carries. Only the fields are kept, so no whole Command is cloned.
    waiting: Vec<(CommandId, String, Option<u64>)>,
    /// Symbols (`""`: every symbol) a fresh order read must still speak for.
    uncertain: HashMap<String, Mark>,
    /// Exclusive Unknown seals, used only by authoritative single-order proofs.
    #[cfg(feature = "order-command-proofs")]
    uncertain_commands: Vec<(u64, CommandId)>,
    epoch: u64,
    /// The engine's clock at the event being handled.
    pub clock: f64,
    /// How long after a write turned Unknown a read must be asked for to end its hold: the venue
    /// may only just be accepting it. Zero on a frame-fed engine, which times its source's reads.
    pub settle_ms: f64,
    /// The venue reconciles an Unknown placement at once, so a later placement
    /// or amend on its symbol may wait for that read (`fence_uncertain_placements`).
    fence_placements: bool,
    /// Admitted placements and amends with their symbols (`None`: unknown), so
    /// an Unknown outcome fences them whether or not a lock scope holds them.
    marks: Vec<(CommandId, Option<Vec<String>>, Held)>,
    /// The newest complete order list each symbol had (`""`: the account), by the epoch its read
    /// was sent in.
    #[cfg(feature = "cancel-split")]
    lists: HashMap<String, u64>,
    /// Scopes held by repair roots, keyed by root rather than any CommandId.
    #[cfg(feature = "repair-mutations")]
    repairs: Vec<(u64, Scope)>,
}

/// Clears on an order read newer than `epoch`.
struct Mark {
    epoch: u64,
    /// No read ends it yet: at this time `OrderLocks::settle` gives it a newer epoch.
    settles_at: Option<f64>,
    /// Refuses placements and amends until then. An order a plain cancel found gone only
    /// needs the read: a cancel cannot have created a duplicate (TEAL-1279).
    blocks: bool,
    held: Held,
}

/// What is known of the writes behind a mark.
#[derive(Clone, Default)]
struct Held {
    /// Stops and take profits that are none of the unconfirmed orders: each was open before
    /// every write behind this mark, and none of those writes edits it. One not named here
    /// cannot be told apart from them (TEAL-1409).
    apart: Vec<String>,
    /// The side all of their orders have; `None` when they differ or one is unknown.
    side: Option<OrderSide>,
}

struct Scope {
    placing: bool,
    sent: bool,
    managed: bool,
    unknown_symbol: bool,
    // An absent-order answer arrived while this placement still held its
    // lock: its reconcile read waits for finish, when a read can clear it.
    absent: bool,
    // Cancels only: two cancel scopes can race only on the same order.
    cancel_only: bool,
    ids: Vec<String>,
    /// The orders the command names, as it names them.
    #[cfg(feature = "cancel-split")]
    named: Vec<String>,
    symbols: Vec<String>,
    all_symbol: Option<String>,
    /// `Mark::held`, should this write end Unknown.
    held: Held,
}

/// The command that has an order a new cancel names.
#[cfg(feature = "cancel-split")]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Busy {
    pub command: CommandId,
    /// It cancels that same order, so its result is the new cancel's too.
    pub cancels: bool,
}

/// `known` with these symbols too, whose orders' side is not known. Beside an engine that cannot
/// tell, one of them means that an order is unconfirmed and nobody knows how many more.
#[cfg(feature = "cancel-split")]
pub(crate) fn with_symbols(
    known: Option<Vec<(String, Option<OrderSide>)>>,
    more: Vec<String>,
) -> Option<Vec<(String, Option<OrderSide>)>> {
    let Some(mut known) = known else {
        return (!more.is_empty()).then(|| vec![(String::new(), None)]);
    };
    for symbol in more {
        match known.iter_mut().find(|(own, _)| *own == symbol) {
            Some((_, side)) => *side = None,
            None => known.push((symbol, None)),
        }
    }
    known.sort_by(|a, b| a.0.cmp(&b.0));
    Some(known)
}

/// `held`: `None` for a mark that blocks nothing.
/// `settles_at`: `Mark::settles_at`, for a mark that blocks.
fn seal(
    marks: &mut HashMap<String, Mark>,
    symbol: &str,
    (epoch, settles_at): (u64, Option<f64>),
    held: Option<&Held>,
) {
    let mark = marks.entry(symbol.to_owned()).or_insert(Mark {
        epoch,
        settles_at: None,
        blocks: false,
        held: Held::default(),
    });
    mark.epoch = epoch;
    let Some(held) = held else { return };
    // The later of the two, whatever the clock did.
    mark.settles_at = match (mark.settles_at, settles_at) {
        (Some(own), Some(new)) => Some(own.max(new)),
        (own, new) => own.or(new),
    };
    if mark.blocks {
        mark.held.apart.retain(|id| held.apart.contains(id));
        mark.held.side = mark.held.side.filter(|side| held.side == Some(*side));
    } else {
        mark.held = held.clone();
    }
    mark.blocks = true;
}

/// A stop or take profit order of its own, open now.
fn standing_stop(store: &Store, order: &Order) -> bool {
    matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
        && order.status == OrderStatus::Open
        && !crate::protective_amend::attached(store, order)
}

/// A position holds one whole stop a side at many venues, so placing one may change the one
/// already there.
fn places_whole_stop(order: &PlaceOrderOpts) -> bool {
    matches!(
        order.kind,
        OrderType::StopLoss | OrderType::TakeProfit | OrderType::TrailingStopLoss
    ) && (order.amount == 0.0 || order.close == Some(true))
}

/// The side of every order `command` places or edits; `None` when they differ or one is unknown.
/// An entry's own stop and take profit are orders on the other side.
fn side_of(command: &Command, store: &Store) -> Option<OrderSide> {
    match command {
        Command::PlaceOrders { orders, .. } => {
            let side = orders.first()?.side;
            let alone = |order: &PlaceOrderOpts| {
                order.side == side && order.stop_loss.is_none() && order.take_profit.is_none()
            };
            orders.iter().all(alone).then_some(side)
        }
        Command::AmendOrder { id, .. } | Command::AmendOrderWithSymbol { id, .. } => {
            store.order(id).map(|order| order.side)
        }
        _ => None,
    }
}

/// The stops `scope`'s write does not touch, as `Held::apart` names them.
fn stops_apart(command: &Command, scope: &Scope, store: &Store) -> Vec<String> {
    let placed: &[PlaceOrderOpts] = match command {
        Command::PlaceOrders { orders, .. } => orders,
        _ => &[],
    };
    if scope.unknown_symbol || placed.iter().any(places_whole_stop) {
        return Vec::new();
    }
    let edited = |order: &Order| {
        let id = native(&order.id);
        scope.ids.iter().any(|edited| edited == id)
            || placed.iter().any(|placed| {
                (placed.replaces_order_id.as_deref()).is_some_and(|replaced| native(replaced) == id)
            })
    };
    (store.orders().iter())
        .filter(|order| {
            scope.symbols.contains(&order.symbol) && standing_stop(store, order) && !edited(order)
        })
        .map(|order| order.id.clone())
        .collect()
}

pub(crate) fn native(id: &str) -> &str {
    [
        "__stop_loss",
        "__take_profit",
        "__trailing_stop_loss",
        // Bitunix legs: `<order>__tp`, ahead of the single-underscore forms.
        "__tp",
        "__sl",
        "_tsl",
        "_sl",
        "_tp",
    ]
    .iter()
    .find_map(|suffix| id.strip_suffix(suffix))
    .unwrap_or(id)
}

/// Whether a cancel-all on `symbol` (empty: every symbol) reaches what `held` holds.
fn covers(symbol: &str, held: &Scope) -> bool {
    symbol.is_empty()
        || held.unknown_symbol
        || held.symbols.iter().any(|own| own == symbol)
        || (held.all_symbol.as_ref()).is_some_and(|own| own.is_empty() || own == symbol)
}

fn mutates(scope: &Scope) -> bool {
    scope.placing || !scope.cancel_only && !scope.ids.is_empty()
}

/// The lock scope a placement, amend or cancel would hold.
fn scope_of(command: &Command, store: &Store, admission: Admission) -> Option<(CommandId, Scope)> {
    let mut scope = Scope {
        ids: Vec::new(),
        #[cfg(feature = "cancel-split")]
        named: Vec::new(),
        symbols: Vec::new(),
        all_symbol: None,
        placing: false,
        cancel_only: false,
        sent: false,
        managed: false,
        unknown_symbol: false,
        absent: false,
        held: Held::default(),
    };
    let input = command;
    let command = match command {
        Command::PlaceOrders { command, orders } => {
            scope.placing = true;
            scope
                .symbols
                .extend(orders.iter().map(|o| o.symbol.clone()));
            *command
        }
        Command::AmendOrderWithSymbol {
            command,
            id,
            symbol,
            ..
        } => {
            scope.ids.push(id.clone());
            scope.symbols.push(symbol.clone());
            *command
        }
        Command::AmendOrder { command, id, .. } => {
            scope.ids.push(id.clone());
            *command
        }
        Command::CancelOrders { command, ids }
        | Command::CancelOrdersWithoutStop { command, ids } => {
            scope.cancel_only = true;
            scope.ids.clone_from(ids);
            *command
        }
        Command::CancelOrdersWithSymbols {
            command, orders, ..
        } => {
            scope.cancel_only = true;
            scope.ids.extend(orders.iter().map(|o| o.id.clone()));
            scope
                .symbols
                .extend(orders.iter().map(|o| o.symbol.clone()));
            *command
        }
        Command::CancelSymbolOrders { command, symbol } => {
            scope.cancel_only = true;
            scope.all_symbol = Some(symbol.clone());
            *command
        }
        _ => return None,
    };
    #[cfg(feature = "cancel-split")]
    scope.named.clone_from(&scope.ids);
    for id in &mut scope.ids {
        let normalized = native(id);
        let order = store.order(id).or_else(|| store.order(normalized));
        if let Some(order) = order {
            scope.symbols.push(order.symbol.clone());
            *id = native(order.parent_id.as_deref().unwrap_or(&order.id)).to_owned();
        } else {
            let routed = matches!(input, Command::CancelOrdersWithSymbols { orders, .. }
                    if orders.iter().any(|order| &order.id == id && !order.symbol.is_empty()))
                || matches!(input, Command::AmendOrderWithSymbol { symbol, .. } if !symbol.is_empty());
            scope.unknown_symbol |= !routed;
            *id = normalized.to_owned();
        }
    }
    if mutates(&scope) {
        scope.held = Held {
            apart: if admission.covers_position {
                Vec::new()
            } else {
                stops_apart(input, &scope, store)
            },
            side: side_of(input, store),
        };
    }
    Some((command, scope))
}

/// Whether `scope` and `held` touch the same order or symbol, as `acquire`
/// decides between two command scopes.
#[cfg(feature = "repair-mutations")]
fn overlaps(scope: &Scope, held: &Scope) -> bool {
    let symbol = |all: &str, other: &Scope| {
        all.is_empty()
            || other.unknown_symbol
            || other.symbols.iter().any(|s| s == all)
            || other
                .all_symbol
                .as_ref()
                .is_some_and(|s| s.is_empty() || s == all)
    };
    scope.ids.iter().any(|id| held.ids.contains(id))
        || scope.all_symbol.as_ref().is_some_and(|s| symbol(s, held))
        || held.all_symbol.as_ref().is_some_and(|s| symbol(s, scope))
}

/// A repair against a foreground scope: two cancel-only scopes conflict only
/// on an explicit order ID; every other pair keeps the symbol overlap.
#[cfg(feature = "repair-mutations")]
fn repair_conflicts(repair: &Scope, foreground: &Scope) -> bool {
    if repair.cancel_only && foreground.cancel_only {
        return repair.ids.iter().any(|id| foreground.ids.contains(id));
    }
    overlaps(repair, foreground) || overlaps(foreground, repair)
}

/// Concurrent order-command scopes; a scope conflict is reported first.
pub(crate) const ACTIVE_SCOPES: usize = 64;
/// An order command refused only by `ACTIVE_SCOPES`; nothing was sent.
pub(crate) const CAPACITY_REACHED: &str =
    "Order command capacity reached: 64 order commands are in flight; retry after one finishes";

/// What the engine and the venue know about a placement or amend before it is admitted.
#[derive(Clone, Copy, Default)]
pub(crate) struct Admission {
    /// It cannot open a position, nor be the unconfirmed order: the placement fence lets it by.
    pub only_closes: bool,
    /// Its own stop covers the whole position, so no stop is `Held::apart`.
    pub covers_position: bool,
}

/// Why entry refused an order command's scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    Conflict(CommandId),
    Capacity(CommandId),
    /// A placement or amend on a symbol whose earlier placement is Unknown.
    Uncertain(CommandId),
}

impl OrderLocks {
    pub fn fencing_placements(fence_placements: bool) -> Self {
        Self {
            fence_placements,
            ..Self::default()
        }
    }

    /// The fresh read an opted-in fence still waits for: `None` when nothing is
    /// fenced, `Some(None)` for every symbol, else the uncertain symbols.
    pub fn fence_reread(&self) -> Option<Option<Vec<String>>> {
        if !self.fence_placements || self.uncertain.is_empty() {
            return None;
        }
        if self.uncertain.contains_key("") {
            return Some(None);
        }
        Some(Some(self.uncertain.keys().cloned().collect()))
    }

    pub fn contains(&self, command: CommandId) -> bool {
        self.active.iter().any(|(id, _)| *id == command)
            || self.waiting.iter().any(|(id, ..)| *id == command)
    }

    /// Admission for a command that holds no lock scope: a placement or amend
    /// is refused (with its ID) while its symbols are uncertain, unless it `only_closes`,
    /// else marked for an Unknown outcome. It holds nothing, so it cannot conflict or
    /// fill capacity.
    pub fn admit_unscoped(
        &mut self,
        command: &Command,
        store: &Store,
        admission: Admission,
    ) -> Result<(), CommandId> {
        let Some((command, scope)) = scope_of(command, store, admission) else {
            return Ok(());
        };
        if !admission.only_closes && self.fenced(&scope) {
            return Err(command);
        }
        self.mark(command, &scope);
        Ok(())
    }

    // Until a fresh order read resolves an Unknown placement, another
    // placement or amend on its symbol could duplicate it. Cancels stay
    // admitted: they cannot place.
    fn fenced(&self, scope: &Scope) -> bool {
        self.fence_placements
            && mutates(scope)
            && (scope.unknown_symbol && self.uncertain("")
                || scope.symbols.iter().any(|symbol| self.uncertain(symbol)))
    }

    fn mark(&mut self, command: CommandId, scope: &Scope) {
        if self.fence_placements && mutates(scope) {
            let symbols = (!scope.unknown_symbol).then(|| scope.symbols.clone());
            self.marks.push((command, symbols, scope.held.clone()));
        }
    }

    /// The open stop or take profit `command` edits, when it is known to be another order
    /// than every unconfirmed one on its symbol.
    pub fn stop_apart<'a>(&self, command: &Command, store: &'a Store) -> Option<&'a Order> {
        let Command::AmendOrder { id, .. } = command else {
            return None;
        };
        let order = store.order(id)?;
        (standing_stop(store, order) && self.apart(&order.symbol).contains(&order.id))
            .then_some(order)
    }

    /// `Held::apart` for `symbol`, over its unconfirmed writes and those without an answer yet.
    pub fn apart(&self, symbol: &str) -> Vec<String> {
        let names = |symbols: &Option<Vec<String>>| {
            (symbols.as_ref()).is_none_or(|symbols| symbols.iter().any(|name| name == symbol))
        };
        if self.uncertain.get("").is_some_and(|mark| mark.blocks) {
            return Vec::new();
        }
        let sealed = self.uncertain.get(symbol).filter(|mark| mark.blocks);
        let in_flight = self.marks.iter().filter(|(_, symbols, _)| names(symbols));
        (sealed.map(|mark| &mark.held.apart).into_iter())
            .chain(in_flight.map(|(.., held)| &held.apart))
            .cloned()
            .reduce(|kept, apart| kept.into_iter().filter(|id| apart.contains(id)).collect())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub fn marked(&self) -> usize {
        self.marks.len()
    }

    /// Settles an admitted placement or amend's mark: an Unknown outcome fences
    /// its symbols and returns them for the reconcile read.
    pub fn settle_mark(
        &mut self,
        command: CommandId,
        unknown: bool,
    ) -> Option<Option<Vec<String>>> {
        let index = self.marks.iter().position(|(id, ..)| *id == command)?;
        let (_, symbols, held) = self.marks.swap_remove(index);
        unknown.then(|| {
            #[cfg(feature = "order-command-proofs")]
            let exclusive = symbols.as_ref().is_some_and(|symbols| {
                !symbols.is_empty()
                    && symbols
                        .iter()
                        .all(|symbol| !self.uncertain.contains_key(symbol))
            });
            self.seal_all(symbols.as_deref(), Some(&held));
            #[cfg(feature = "order-command-proofs")]
            {
                self.uncertain_commands
                    .retain(|(epoch, _)| self.uncertain.values().any(|held| held.epoch == *epoch));
                if exclusive {
                    self.uncertain_commands.push((self.epoch, command));
                }
            }
            symbols
        })
    }

    #[cfg(test)]
    pub fn acquire(&mut self, command: &Command, store: &Store) -> Result<(), Refusal> {
        self.acquire_admitting(command, store, Admission::default())
    }

    /// `acquire`, with what is known about the write.
    pub fn acquire_admitting(
        &mut self,
        command: &Command,
        store: &Store,
        admission: Admission,
    ) -> Result<(), Refusal> {
        let Some((command, scope)) = scope_of(command, store, admission) else {
            return Ok(());
        };
        if !admission.only_closes && self.fenced(&scope) {
            return Err(Refusal::Uncertain(command));
        }
        if self.active.iter().any(|(_, held)| {
            scope.ids.iter().any(|id| held.ids.contains(id))
                || (scope.all_symbol.as_ref()).is_some_and(|s| covers(s, held))
                || (held.all_symbol.as_ref()).is_some_and(|s| covers(s, &scope))
        }) {
            return Err(Refusal::Conflict(command));
        }
        #[cfg(feature = "repair-mutations")]
        if self
            .repairs
            .iter()
            .any(|(_, held)| repair_conflicts(held, &scope))
        {
            return Err(Refusal::Conflict(command));
        }
        if self.held_scopes() >= ACTIVE_SCOPES {
            return Err(Refusal::Capacity(command));
        }
        self.mark(command, &scope);
        self.active.push((command, scope));
        Ok(())
    }

    #[inline(always)]
    fn repair_placing_cfg(&self, _symbol: &str) -> bool {
        #[cfg(feature = "repair-mutations")]
        return self.repair_placing(_symbol);
        #[cfg(not(feature = "repair-mutations"))]
        false
    }

    fn held_scopes(&self) -> usize {
        #[cfg(feature = "repair-mutations")]
        return self.active.len() + self.repairs.len();
        #[cfg(not(feature = "repair-mutations"))]
        self.active.len()
    }

    /// Whether a repair root holds a placing scope on `symbol` (empty: any).
    #[cfg(feature = "repair-mutations")]
    fn repair_placing(&self, symbol: &str) -> bool {
        self.repairs.iter().any(|(_, held)| {
            held.placing && (symbol.is_empty() || held.symbols.iter().any(|s| s == symbol))
        })
    }

    /// A repair root's exact cancel IDs and symbols; `placing` reserves the
    /// symbol for its declared placement from admission. Refuses on conflict.
    #[cfg(feature = "repair-mutations")]
    pub fn acquire_repair(
        &mut self,
        root: u64,
        ids: Vec<String>,
        symbols: Vec<String>,
        placing: bool,
    ) -> Result<(), Refusal> {
        let scope = Scope {
            placing,
            cancel_only: !placing,
            sent: false,
            managed: true,
            unknown_symbol: false,
            absent: false,
            ids,
            #[cfg(feature = "cancel-split")]
            named: Vec::new(),
            symbols,
            all_symbol: None,
            held: Held::default(),
        };
        let conflict = self
            .active
            .iter()
            .any(|(_, held)| repair_conflicts(&scope, held))
            || self
                .repairs
                .iter()
                .any(|(_, held)| overlaps(&scope, held) || overlaps(held, &scope));
        if conflict {
            return Err(Refusal::Conflict(0));
        }
        if self.held_scopes() >= ACTIVE_SCOPES {
            return Err(Refusal::Capacity(0));
        }
        self.repairs.push((root, scope));
        Ok(())
    }

    #[cfg(feature = "repair-mutations")]
    pub fn note_repair_write(&mut self, root: u64) {
        if let Some((_, scope)) = self.repairs.iter_mut().find(|(id, _)| *id == root) {
            scope.sent |= scope.placing;
        }
    }

    /// Release a repair root's scope. A sent placement that failed marks its
    /// symbols uncertain, exactly as a command's `finish` does.
    #[cfg(feature = "repair-mutations")]
    pub fn finish_repair(&mut self, root: u64, failed: bool) -> Vec<String> {
        let mut marked = Vec::new();
        if failed
            && let Some((_, scope)) = self
                .repairs
                .iter()
                .find(|(id, scope)| *id == root && scope.placing && scope.sent)
        {
            self.epoch = self.epoch.saturating_add(1);
            let at = (self.epoch, self.settles_at());
            for symbol in &scope.symbols {
                seal(&mut self.uncertain, symbol, at, Some(&scope.held));
            }
            marked.clone_from(&scope.symbols);
        }
        self.repairs.retain(|(id, _)| *id != root);
        marked
    }

    /// The command that has order `id` now, so a cancel of it cannot go out beside. `symbol` is
    /// the caller's word for an order the store does not list; empty: unknown.
    #[cfg(feature = "cancel-split")]
    pub fn busy(&self, id: &str, symbol: &str, store: &Store) -> Option<Busy> {
        let row = store.order(id).or_else(|| store.order(native(id)));
        let root = row.map_or(native(id), |row| {
            native(row.parent_id.as_deref().unwrap_or(&row.id))
        });
        let symbol = row.map_or(symbol, |row| &row.symbol);
        self.active.iter().find_map(|(command, held)| {
            let covered =
                (held.all_symbol.as_ref()).is_some_and(|all| all.is_empty() || symbol == all);
            // It may be on that symbol, so it waits, but the answer says nothing of it.
            let maybe = held.all_symbol.is_some() && symbol.is_empty();
            // Its entry's cancel ends a leg too, never the other way round.
            let named =
                |own: &String| own == id || own == root && row.is_some_and(|r| r.id != *own);
            (covered || maybe || held.ids.iter().any(|own| own == root)).then(|| Busy {
                command: *command,
                cancels: held.cancel_only && (covered || held.named.iter().any(named)),
            })
        })
    }

    /// The cancels under way on what a cancel-all on `symbol` reaches.
    #[cfg(feature = "cancel-split")]
    pub fn cancels_on(&self, symbol: &str) -> Vec<CommandId> {
        (self.active.iter())
            .filter(|(_, held)| held.cancel_only && covers(symbol, held))
            .map(|(command, _)| *command)
            .collect()
    }

    /// Whether a repair has something a cancel-all on `symbol` reaches.
    #[cfg(feature = "cancel-split")]
    pub fn repairs_on(&self, _symbol: &str) -> bool {
        #[cfg(feature = "repair-mutations")]
        return (self.repairs.iter()).any(|(_, held)| covers(_symbol, held));
        #[cfg(not(feature = "repair-mutations"))]
        false
    }

    /// Whether no command holds anything a cancel-all on `symbol` reaches.
    #[cfg(feature = "cancel-split")]
    pub fn clear_of(&self, symbol: &str) -> bool {
        !self.repairs_on(symbol) && !(self.active.iter()).any(|(_, held)| covers(symbol, held))
    }

    fn placed_on(&self, symbol: &str) -> bool {
        (self.active.iter()).any(|(_, held)| {
            held.placing && (symbol.is_empty() || held.symbols.iter().any(|own| own == symbol))
        })
    }

    /// The orders `command` named, in its order.
    #[cfg(feature = "cancel-split")]
    pub fn named_by(&self, command: CommandId) -> Vec<String> {
        let own = self.active.iter().find(|(id, _)| *id == command);
        own.map_or_else(Vec::new, |(_, scope)| scope.named.clone())
    }

    /// Whether an order on `symbol` is unconfirmed.
    pub fn holds(&self, symbol: &str) -> bool {
        self.fence_placements && self.uncertain(symbol)
    }

    pub fn defer(&mut self, command: &Command, receipt: Option<u64>) -> bool {
        if let Command::CancelSymbolOrders { command, symbol } = command
            && (self.placed_on(symbol) || self.repair_placing_cfg(symbol))
        {
            if self.waiting.len() >= 64 {
                return false;
            }
            self.waiting.push((*command, symbol.clone(), receipt));
            return true;
        }
        false
    }

    /// Caller-wait receipts the deferred commands carry.
    pub fn carries(&self, receipt: u64) -> bool {
        self.waiting.iter().any(|(.., held)| *held == Some(receipt))
    }

    pub fn ready(&mut self) -> Vec<(Command, Option<u64>)> {
        #[cfg(feature = "repair-mutations")]
        let repairs = &self.repairs;
        let active = &self.active;
        self.waiting
            .extract_if(.., |(_, symbol, ..)| {
                #[cfg(feature = "repair-mutations")]
                if repairs.iter().any(|(_, held)| {
                    held.placing && (symbol.is_empty() || held.symbols.contains(symbol))
                }) {
                    return false;
                }
                !active.iter().any(|(_, held)| {
                    held.placing && (symbol.is_empty() || held.symbols.contains(symbol))
                })
            })
            .map(|(command, symbol, receipt)| {
                (Command::CancelSymbolOrders { command, symbol }, receipt)
            })
            .collect()
    }

    /// Returns the symbols this finish newly marks uncertain (an empty symbol
    /// means every symbol); the engine schedules their reconcile read.
    pub fn finish(&mut self, command: CommandId, failed: bool) -> Vec<String> {
        let mut marked = Vec::new();
        if failed
            && let Some((_, scope)) = self
                .active
                .iter()
                .find(|(id, scope)| *id == command && scope.placing && scope.sent)
        {
            self.epoch = self.epoch.saturating_add(1);
            let at = (self.epoch, self.settles_at());
            for symbol in &scope.symbols {
                seal(&mut self.uncertain, symbol, at, Some(&scope.held));
            }
            marked.clone_from(&scope.symbols);
            if scope.symbols.is_empty() {
                seal(&mut self.uncertain, "", at, Some(&Held::default()));
                marked.push(String::new());
            }
        }
        self.active.retain(|(id, _)| *id != command);
        self.marks.retain(|(id, ..)| *id != command);
        marked
    }
    #[cfg(test)]
    pub fn fence(&mut self, symbols: Option<&[String]>) {
        self.fence_apart(symbols, &[]);
    }

    /// Fence symbols (`None`: every symbol) until a fresh order read clears them through
    /// `reconciled`; `apart` names the stops the unconfirmed order is not (`Held::apart`).
    pub fn fence_apart(&mut self, symbols: Option<&[String]>, apart: &[String]) {
        let held = Held {
            apart: apart.to_vec(),
            side: None,
        };
        self.seal_all(symbols, Some(&held));
    }

    /// Ask for that same read. An absent-order answer proved the order is not open, not that
    /// it was cancelled; `blocks` as for `fence_apart`, and a standing fence keeps blocking.
    pub fn mark_uncertain(&mut self, symbols: Option<&[String]>, blocks: bool) {
        self.seal_all(symbols, blocks.then(Held::default).as_ref());
    }

    fn seal_all(&mut self, symbols: Option<&[String]>, held: Option<&Held>) {
        self.epoch = self.epoch.saturating_add(1);
        let at = (self.epoch, self.settles_at());
        match symbols {
            Some(symbols) => {
                for symbol in symbols {
                    seal(&mut self.uncertain, symbol, at, held);
                }
            }
            None => seal(&mut self.uncertain, "", at, held),
        }
    }

    /// A fresh single-order read proves this command, never a coalesced fence.
    #[cfg(feature = "order-command-proofs")]
    pub fn reconciled_command(&mut self, command: CommandId, symbol: &str, token: u64) {
        if !symbol.is_empty()
            && token != u64::MAX
            && self.uncertain.get(symbol).is_some_and(|mark| {
                mark.epoch <= token && self.uncertain_commands.contains(&(mark.epoch, command))
            })
        {
            self.uncertain.remove(symbol);
        }
    }

    /// Defer the reconcile read of an absent-order answer to this command's
    /// finish while its placing scope is held (a read now could not clear the
    /// fence). False when the command holds no placing scope.
    pub fn defer_absent(&mut self, command: CommandId) -> bool {
        match self
            .active
            .iter_mut()
            .find(|(id, scope)| *id == command && scope.placing)
        {
            Some((_, scope)) => {
                scope.absent = true;
                true
            }
            None => false,
        }
    }

    pub fn absent_pending(&self, command: CommandId) -> bool {
        self.active
            .iter()
            .any(|(id, scope)| *id == command && scope.absent)
    }

    /// What a reconcile read must cover for this held command: `None` is a
    /// full read (unrouted IDs or an all-symbol cancel), else its symbols.
    pub fn reconcile_scope(&self, command: CommandId) -> Option<Option<Vec<String>>> {
        let (_, scope) = self.active.iter().find(|(id, _)| *id == command)?;
        let mut symbols = scope.symbols.clone();
        match &scope.all_symbol {
            Some(symbol) if symbol.is_empty() => return Some(None),
            Some(symbol) => symbols.push(symbol.clone()),
            None => {}
        }
        if scope.unknown_symbol || symbols.is_empty() || symbols.iter().any(String::is_empty) {
            return Some(None);
        }
        // The engine de-duplicates when it drains; no sort here (wasm size).
        Some(Some(symbols))
    }

    pub fn resolved(&mut self, command: CommandId) {
        if let Some((_, scope)) = self
            .active
            .iter_mut()
            .find(|(id, scope)| *id == command && scope.placing && !scope.managed)
        {
            scope.sent = false;
        }
    }

    pub fn managed_resolved(&mut self, command: CommandId) {
        if let Some((_, scope)) = self
            .active
            .iter_mut()
            .find(|(id, scope)| *id == command && scope.placing && scope.managed)
        {
            scope.sent = false;
        }
    }

    pub fn note_write(&mut self) {
        for (_, scope) in &mut self.active {
            if scope.placing && !scope.managed {
                scope.sent = true;
            }
        }
    }

    /// New owned preflight cannot erase evidence of an earlier legacy send.
    #[cfg(feature = "http-plans")]
    pub fn can_manage_unsent(&self, command: CommandId) -> bool {
        self.active
            .iter()
            .find(|(id, _)| *id == command)
            .is_none_or(|(_, scope)| !scope.sent)
    }

    pub fn manage(&mut self, command: CommandId) {
        if let Some((_, scope)) = self.active.iter_mut().find(|(id, _)| *id == command) {
            scope.managed = true;
        }
    }

    pub fn note_command_write(&mut self, command: CommandId) {
        if let Some((_, scope)) = self.active.iter_mut().find(|(id, _)| *id == command)
            && scope.placing
        {
            scope.sent = true;
        }
    }

    /// Whether an unconfirmed write blocks `symbol` (empty: any symbol).
    pub fn uncertain(&self, symbol: &str) -> bool {
        let blocks = |symbol: &str| self.uncertain.get(symbol).is_some_and(|mark| mark.blocks);
        blocks("")
            || blocks(symbol)
            || symbol.is_empty() && self.uncertain.values().any(|mark| mark.blocks)
    }

    pub fn token(&self) -> u64 {
        self.epoch
    }

    /// Start a new epoch with nothing sealed: reads released from now on are
    /// newer than any already out.
    pub fn advance(&mut self) -> u64 {
        self.epoch = self.epoch.saturating_add(1);
        self.epoch
    }

    /// The symbols (`""`: every symbol) a read can end the hold of from now on, if it is asked for
    /// now: every read already out is older than their new epoch.
    pub fn settle(&mut self, now: f64) -> Vec<String> {
        let due = |mark: &Mark| {
            mark.settles_at
                .is_some_and(|at| at <= now || !now.is_finite())
        };
        if !self.uncertain.values().any(due) {
            return Vec::new();
        }
        self.epoch = self.epoch.saturating_add(1);
        let mut settled = Vec::new();
        for (symbol, mark) in &mut self.uncertain {
            if due(mark) {
                #[cfg(feature = "order-command-proofs")]
                for (epoch, _) in &mut self.uncertain_commands {
                    if *epoch == mark.epoch {
                        *epoch = self.epoch;
                    }
                }
                mark.epoch = self.epoch;
                mark.settles_at = None;
                settled.push(symbol.clone());
            }
        }
        settled
    }

    /// `Mark::settles_at` for a write that turns Unknown now.
    fn settles_at(&self) -> Option<f64> {
        let waits = self.fence_placements && self.settle_ms > 0.0 && self.clock.is_finite();
        waits.then_some(self.clock + self.settle_ms)
    }

    /// When the next hold settles.
    pub fn settles_next(&self) -> Option<f64> {
        let waits = self.uncertain.values().filter_map(|mark| mark.settles_at);
        waits.min_by(f64::total_cmp)
    }

    /// Each symbol awaiting a read (`""`: every symbol) with the epoch that sealed it.
    pub fn uncertain_epochs(&self) -> impl Iterator<Item = (&str, u64)> {
        self.uncertain
            .iter()
            .map(|(symbol, mark)| (symbol.as_str(), mark.epoch))
    }

    /// Every symbol (`""`: every symbol) whose placement or amend has no answer
    /// yet, or an Unknown one that still refuses others. May repeat a symbol.
    pub fn unanswered(&self) -> Vec<String> {
        let blocking = self.uncertain.iter().filter(|(_, mark)| mark.blocks);
        let in_flight = self.marks.iter().flat_map(|(_, symbols, _)| match symbols {
            Some(symbols) => symbols.clone(),
            None => vec![String::new()],
        });
        blocking
            .map(|(symbol, _)| symbol.clone())
            .chain(in_flight)
            .collect()
    }

    /// `unanswered`, each symbol once, with the side its orders are known to have. `None` where
    /// the venue's Unknown writes are not tracked, so nothing held proves nothing.
    pub fn unconfirmed(&self) -> Option<Vec<(String, Option<OrderSide>)>> {
        if !self.fence_placements {
            return None;
        }
        let account = [String::new()];
        let sealed = (self.uncertain.iter())
            .filter(|(_, mark)| mark.blocks)
            .map(|(symbol, mark)| (symbol, mark.held.side));
        let in_flight = self.marks.iter().flat_map(|(_, symbols, held)| {
            (symbols.as_deref().unwrap_or(&account).iter()).map(|symbol| (symbol, held.side))
        });
        let mut named: Vec<(String, Option<OrderSide>)> = Vec::new();
        for (symbol, side) in sealed.chain(in_flight) {
            match named.iter_mut().find(|(name, _)| name == symbol) {
                Some((_, known)) => *known = known.filter(|known| side == Some(*known)),
                None => named.push((symbol.clone(), side)),
            }
        }
        named.sort_by(|a, b| a.0.cmp(&b.0));
        Some(named)
    }

    /// A whole-account read cleared every fence up to `token` but `unproven`
    /// symbols; an empty symbol there means any fence may be its row's.
    pub fn reconciled_except(&mut self, unproven: &[String], token: u64) {
        if unproven.iter().any(String::is_empty) {
            return;
        }
        if unproven.is_empty() {
            return self.reconciled(None, token);
        }
        let symbols: Vec<String> = self
            .uncertain
            .keys()
            .filter(|symbol| !symbol.is_empty() && !unproven.contains(symbol))
            .cloned()
            .collect();
        for symbol in symbols {
            self.reconciled(Some(&symbol), token);
        }
    }

    /// A complete order list on `symbol` (`None`: the account), read in epoch `token`.
    pub fn reconciled(&mut self, symbol: Option<&str>, token: u64) {
        #[cfg(feature = "cancel-split")]
        {
            let list = self.lists.entry(symbol.unwrap_or("").to_owned());
            let newest = list.or_default();
            *newest = token.max(*newest);
        }
        self.lift(symbol, token);
    }

    /// Whether a complete order list on `symbol` was asked for in epoch `since` or later.
    #[cfg(feature = "cancel-split")]
    pub fn listed_since(&self, symbol: &str, since: u64) -> bool {
        let own = |symbol: &str| self.lists.get(symbol).is_some_and(|read| *read >= since);
        own("") || !symbol.is_empty() && own(symbol)
    }

    /// Ends the hold on `symbol` that `token` still covers, whether or not a read did.
    pub fn lift(&mut self, symbol: Option<&str>, token: u64) {
        if self.repair_placing_cfg(symbol.unwrap_or("")) {
            return;
        }
        if self.active.iter().any(|(_, scope)| {
            scope.placing
                && symbol.is_none_or(|s| {
                    scope
                        .symbols
                        .iter()
                        .any(|held| held.is_empty() || held == s)
                })
        }) {
            return;
        }
        if let Some(symbol) = symbol {
            if self
                .uncertain
                .get(symbol)
                .is_some_and(|mark| mark.epoch <= token && mark.settles_at.is_none())
            {
                self.uncertain.remove(symbol);
            }
        } else {
            self.uncertain
                .retain(|_, mark| mark.epoch > token || mark.settles_at.is_some());
        }
    }
}

#[cfg(all(test, feature = "order-command-proofs"))]
mod command_proof_tests {
    use super::*;

    fn admit_amend(locks: &mut OrderLocks, command: CommandId, symbol: &str) {
        locks
            .admit_unscoped(
                &Command::AmendOrderWithSymbol {
                    command,
                    id: command.to_string(),
                    symbol: symbol.into(),
                    price: Some(1.),
                    amount: None,
                },
                &Store::default(),
                Admission::default(),
            )
            .unwrap();
    }

    #[test]
    fn a_single_order_proof_lifts_only_its_exclusive_command_fence() {
        let mut locks = OrderLocks::fencing_placements(true);
        admit_amend(&mut locks, 1, "BTCUSDT");
        admit_amend(&mut locks, 2, "ETHUSDT");
        locks.settle_mark(1, true);
        locks.settle_mark(2, true);
        locks.reconciled_command(1, "BTCUSDT", 0);
        locks.reconciled_command(2, "BTCUSDT", locks.token());
        assert!(locks.uncertain("BTCUSDT"));
        locks.reconciled_command(1, "BTCUSDT", locks.token());
        assert!(!locks.uncertain("BTCUSDT"));
        assert!(locks.uncertain("ETHUSDT"));
        admit_amend(&mut locks, 3, "BTCUSDT");
    }

    #[test]
    fn single_order_proofs_cannot_clear_coalesced_or_unattributed_fences() {
        for other in 0..3 {
            let mut locks = OrderLocks::fencing_placements(true);
            admit_amend(&mut locks, 1, "BTCUSDT");
            if other == 0 {
                admit_amend(&mut locks, 2, "BTCUSDT");
                locks.settle_mark(2, true);
            } else if other == 1 {
                locks.fence(Some(&["BTCUSDT".into()]));
            }
            locks.settle_mark(1, true);
            if other == 2 {
                locks.fence(Some(&["BTCUSDT".into()]));
            }
            locks.reconciled_command(1, "BTCUSDT", locks.token());
            locks.reconciled_command(2, "BTCUSDT", locks.token());
            assert!(locks.uncertain("BTCUSDT"), "{other}");
            locks.reconciled(Some("BTCUSDT"), locks.token());
            assert!(!locks.uncertain("BTCUSDT"), "full census still lifts");
        }
    }

    #[test]
    fn a_single_order_proof_never_clears_an_account_fence() {
        let mut locks = OrderLocks::fencing_placements(true);
        admit_amend(&mut locks, 1, "BTCUSDT");
        locks.settle_mark(1, true);
        locks.fence(None);
        locks.reconciled_command(1, "BTCUSDT", locks.token());
        locks.reconciled_command(1, "", locks.token());
        assert!(locks.uncertain("BTCUSDT"));
        assert!(locks.uncertain("ETHUSDT"));
    }

    #[test]
    fn command_reuse_and_epoch_exhaustion_cannot_reuse_an_old_proof() {
        let mut locks = OrderLocks::fencing_placements(true);
        admit_amend(&mut locks, 1, "BTCUSDT");
        locks.settle_mark(1, true);
        let old_read = locks.token();
        locks.reconciled(Some("BTCUSDT"), old_read);
        admit_amend(&mut locks, 1, "BTCUSDT");
        locks.settle_mark(1, true);
        locks.reconciled_command(1, "BTCUSDT", old_read);
        assert!(locks.uncertain("BTCUSDT"));
        locks.reconciled_command(1, "BTCUSDT", locks.token());
        assert!(!locks.uncertain("BTCUSDT"));
        admit_amend(&mut locks, 1, "BTCUSDT");
        locks.epoch = u64::MAX - 1;
        locks.settle_mark(1, true);
        locks.reconciled_command(1, "BTCUSDT", locks.token());
        assert!(locks.uncertain("BTCUSDT"));
    }

    #[test]
    fn duplicate_symbols_in_one_command_keep_exclusive_attribution() {
        let mut locks = OrderLocks::fencing_placements(true);
        locks.marks.push((
            1,
            Some(vec!["BTCUSDT".into(), "BTCUSDT".into()]),
            Held::default(),
        ));
        locks.settle_mark(1, true);
        locks.reconciled_command(1, "BTCUSDT", locks.token());
        assert!(!locks.uncertain("BTCUSDT"));
    }
}

#[cfg(test)]
mod managed_tests {
    use super::*;

    /// A rejected row naming no market could be any uncertain write: the read's
    /// coverage says so with "", and no fence clears from that read.
    #[test]
    fn a_rejection_without_a_market_clears_no_fence() {
        let mut locks = OrderLocks::default();
        locks.fence(Some(&["BTCUSDT".into(), "ETHUSDT".into()]));
        let mut coverage = crate::coverage::RowAdmission::<String>::default();
        coverage.reject(None);
        assert_eq!(coverage.unproven(), [String::new()]);
        locks.reconciled_except(coverage.unproven(), locks.token());
        assert!(locks.uncertain("BTCUSDT") && locks.uncertain("ETHUSDT"));
        // The control: a clean read of the same epoch clears both.
        locks.reconciled_except(&[], locks.token());
        assert!(!locks.uncertain("BTCUSDT") && !locks.uncertain("ETHUSDT"));
    }

    #[test]
    fn a_double_underscore_leg_locks_its_parent_order() {
        let amend = |command, id: &str| Command::AmendOrder {
            command,
            id: id.into(),
            price: Some(1.),
            amount: None,
        };
        let cancel = |command, id: &str| Command::CancelOrders {
            command,
            ids: vec![id.into()],
        };
        let mut locks = OrderLocks::default();
        locks
            .acquire(&amend(1, "one__tp"), &Store::default())
            .unwrap();
        assert!(locks.acquire(&cancel(2, "one"), &Store::default()).is_err());
        assert!(
            locks
                .acquire(&amend(3, "one__sl"), &Store::default())
                .is_err()
        );
        assert_eq!(locks.acquire(&cancel(4, "one_"), &Store::default()), Ok(()));
    }

    #[test]
    fn an_order_write_is_unanswered_from_admission_until_a_read_settles_it() {
        let amend = |command, symbol: &str| Command::AmendOrderWithSymbol {
            command,
            id: "one".into(),
            symbol: symbol.into(),
            price: Some(1.),
            amount: None,
        };
        let store = Store::default();
        let mut locks = OrderLocks::fencing_placements(true);
        for (command, symbol) in [(1, "BTCUSDT"), (2, "ETHUSDT")] {
            locks
                .admit_unscoped(&amend(command, symbol), &store, Admission::default())
                .unwrap();
        }
        assert_eq!(locks.unanswered(), ["BTCUSDT", "ETHUSDT"]);
        locks.settle_mark(1, false);
        assert_eq!(locks.unanswered(), ["ETHUSDT"]);
        locks.settle_mark(2, true);
        assert_eq!(locks.unanswered(), ["ETHUSDT"]);
        // A cancel that found its order gone refuses nothing, so nothing is handed on.
        locks.mark_uncertain(Some(&["SOLUSDT".into()]), false);
        assert_eq!(locks.unanswered(), ["ETHUSDT"]);
        locks.reconciled(None, locks.token());
        assert!(locks.unanswered().is_empty());
    }

    #[test]
    fn one_managed_release_and_an_opaque_legacy_send_cannot_mark_an_unsent_sibling_sent() {
        let mut locks = OrderLocks::default();
        let store = Store::default();
        for command in [7, 8] {
            locks
                .acquire(
                    &Command::PlaceOrders {
                        command,
                        orders: vec![],
                    },
                    &store,
                )
                .unwrap();
            locks.manage(command);
        }
        locks.note_command_write(7);
        locks.note_write(); // An unrelated legacy request cannot supply evidence.
        locks.finish(8, true);
        assert!(
            !locks.uncertain(""),
            "unsent sibling acquired phantom uncertainty"
        );
        locks.finish(7, true);
        assert!(
            locks.uncertain(""),
            "released unresolved write lost its uncertainty"
        );
    }

    #[test]
    fn legacy_placement_uncertainty_is_preserved_until_its_migration() {
        let mut locks = OrderLocks::default();
        locks
            .acquire(
                &Command::PlaceOrders {
                    command: 7,
                    orders: vec![],
                },
                &Store::default(),
            )
            .unwrap();
        locks.note_write();
        locks.finish(7, true);
        assert!(locks.uncertain(""));
    }
}

#[cfg(all(test, feature = "repair-mutations"))]
mod repair_cancel_overlap_tests {
    use super::*;

    fn cancel_all(command: CommandId) -> Command {
        Command::CancelSymbolOrders {
            command,
            symbol: "S".into(),
        }
    }
    fn cancel(command: CommandId, id: &str) -> Command {
        Command::CancelOrders {
            command,
            ids: vec![id.into()],
        }
    }
    fn amend(command: CommandId, id: &str) -> Command {
        Command::AmendOrder {
            command,
            id: id.into(),
            price: Some(1.),
            amount: None,
        }
    }
    fn repair(locks: &mut OrderLocks, root: u64, id: &str, placing: bool) -> Result<(), Refusal> {
        locks.acquire_repair(root, vec![id.into()], vec!["S".into()], placing)
    }

    #[test]
    fn a_repair_cancel_runs_beside_a_held_foreground_cancel_all() {
        let mut locks = OrderLocks::default();
        locks.acquire(&cancel_all(1), &Store::default()).unwrap();
        assert_eq!(repair(&mut locks, 10, "late", false), Ok(()));
    }

    #[test]
    fn a_repair_cancel_conflicts_only_on_a_foreground_cancels_exact_id() {
        let mut locks = OrderLocks::default();
        locks.acquire(&cancel(1, "x"), &Store::default()).unwrap();
        assert_eq!(
            repair(&mut locks, 10, "x", false),
            Err(Refusal::Conflict(0))
        );
        assert_eq!(repair(&mut locks, 11, "y", false), Ok(()));
    }

    #[test]
    fn a_placing_repair_still_conflicts_with_a_foreground_cancel_all() {
        let mut locks = OrderLocks::default();
        locks.acquire(&cancel_all(1), &Store::default()).unwrap();
        assert_eq!(repair(&mut locks, 10, "x", true), Err(Refusal::Conflict(0)));
    }

    #[test]
    fn a_foreground_cancel_all_runs_beside_a_held_repair_cancel() {
        let mut locks = OrderLocks::default();
        repair(&mut locks, 10, "late", false).unwrap();
        assert_eq!(locks.acquire(&cancel_all(1), &Store::default()), Ok(()));
        assert_eq!(
            locks.acquire(&cancel(2, "late"), &Store::default()),
            Err(Refusal::Conflict(2)),
            "the same order still conflicts"
        );
        assert_eq!(
            locks.acquire(&amend(3, "late"), &Store::default()),
            Err(Refusal::Conflict(3)),
            "a non-cancel foreground scope keeps the full rule"
        );
    }

    #[test]
    fn a_foreground_cancel_all_still_conflicts_with_a_held_placing_repair() {
        let mut locks = OrderLocks::default();
        repair(&mut locks, 10, "x", true).unwrap();
        assert_eq!(
            locks.acquire(&cancel_all(1), &Store::default()),
            Err(Refusal::Conflict(1))
        );
    }

    #[test]
    fn repair_against_repair_is_unchanged() {
        let mut locks = OrderLocks::default();
        repair(&mut locks, 10, "x", false).unwrap();
        assert_eq!(
            repair(&mut locks, 11, "x", false),
            Err(Refusal::Conflict(0))
        );
    }

    #[test]
    fn a_read_keeps_only_the_unproven_fences() {
        let mut locks = OrderLocks::fencing_placements(true);
        locks.fence(Some(&["A".to_owned(), "B".to_owned()]));
        locks.reconciled_except(&[String::new()], locks.token());
        assert!(locks.uncertain("A") && locks.uncertain("B"));
        locks.reconciled_except(&["A".to_owned()], locks.token());
        assert!(locks.uncertain("A") && !locks.uncertain("B"));
        locks.reconciled_except(&[], locks.token());
        assert!(!locks.uncertain("A"));
    }

    #[test]
    fn only_an_enforced_close_passes_the_fence() {
        let close = Command::PlaceOrders {
            command: 1,
            orders: vec![
                serde_json::from_value(serde_json::json!({
                    "symbol": "A", "type": "market", "side": "sell", "amount": 1, "reduceOnly": true
                }))
                .unwrap(),
            ],
        };
        let mut locks = OrderLocks::fencing_placements(true);
        locks.fence(Some(&["A".to_owned()]));
        assert!(locks.acquire(&close, &Store::default()).is_err());
        assert!(
            locks
                .acquire_admitting(
                    &close,
                    &Store::default(),
                    Admission {
                        only_closes: true,
                        ..Admission::default()
                    }
                )
                .is_ok()
        );
    }
}

#[cfg(test)]
mod unconfirmed_tests {
    use super::*;
    use OrderSide::{Buy, Sell};

    /// Admits a placement of `(symbol, side)` orders, as a command that holds no scope does.
    fn place(locks: &mut OrderLocks, command: CommandId, orders: Vec<PlaceOrderOpts>) {
        let command = Command::PlaceOrders { command, orders };
        let closes = Admission {
            only_closes: true,
            ..Admission::default()
        };
        (locks.admit_unscoped(&command, &Store::default(), closes)).unwrap();
    }
    fn limit(symbol: &str, side: &str) -> PlaceOrderOpts {
        let order = format!(
            r#"{{"symbol":"{symbol}","type":"limit","side":"{side}","amount":1,"price":1}}"#
        );
        serde_json::from_str(&order).unwrap()
    }
    fn told(locks: &OrderLocks) -> Vec<(String, Option<OrderSide>)> {
        locks.unconfirmed().unwrap()
    }

    #[test]
    fn a_write_is_unconfirmed_from_its_send_until_its_answer_or_a_fresh_read() {
        let mut locks = OrderLocks::fencing_placements(true);
        assert_eq!(told(&locks), []);
        place(&mut locks, 1, vec![limit("BTC", "buy")]);
        place(&mut locks, 2, vec![limit("ETH", "sell")]);
        let both = [("BTC".to_owned(), Some(Buy)), ("ETH".into(), Some(Sell))];
        assert_eq!(told(&locks), both, "in flight");
        locks.settle_mark(1, false);
        locks.settle_mark(2, true);
        assert_eq!(told(&locks), both[1..], "one answered, one lost");
        locks.reconciled(Some("ETH"), locks.token());
        assert_eq!(told(&locks), []);
    }

    #[test]
    fn a_side_is_named_only_where_every_order_of_the_coin_has_it() {
        let mut locks = OrderLocks::fencing_placements(true);
        place(&mut locks, 1, vec![limit("BTC", "buy")]);
        locks.settle_mark(1, true);
        place(&mut locks, 2, vec![limit("BTC", "buy")]);
        assert_eq!(told(&locks), [("BTC".to_owned(), Some(Buy))]);
        locks.settle_mark(2, true);
        assert_eq!(told(&locks), [("BTC".to_owned(), Some(Buy))]);
        place(&mut locks, 3, vec![limit("BTC", "sell")]);
        assert_eq!(told(&locks), [("BTC".to_owned(), None)]);
        locks.settle_mark(3, true);
        assert_eq!(told(&locks), [("BTC".to_owned(), None)]);

        // An entry's own stop is an order on the other side.
        let mut with_stop = limit("ETH", "buy");
        with_stop.stop_loss = Some(0.5);
        place(&mut locks, 4, vec![with_stop]);
        assert!(told(&locks).contains(&("ETH".to_owned(), None)));
    }

    #[test]
    fn an_order_only_known_gone_is_not_unconfirmed_and_an_unknown_coin_is_the_account() {
        let mut locks = OrderLocks::fencing_placements(true);
        locks.mark_uncertain(Some(&["BTC".to_owned()]), false);
        assert_eq!(told(&locks), []);
        locks.fence(None);
        assert_eq!(told(&locks), [(String::new(), None)]);
    }

    #[test]
    fn a_venue_that_tracks_no_unknown_write_cannot_tell() {
        assert_eq!(OrderLocks::default().unconfirmed(), None);
    }
}

#[cfg(test)]
mod settle_tests {
    use super::*;

    fn unknown(at: f64) -> OrderLocks {
        let mut locks = OrderLocks::fencing_placements(true);
        locks.settle_ms = 3_000.;
        locks.clock = at;
        locks.fence(Some(&["A".to_owned()]));
        locks
    }

    #[test]
    fn only_a_read_asked_for_once_the_order_could_have_landed_ends_its_hold() {
        for symbol in [Some("A"), None] {
            let mut locks = unknown(100.);
            let early = locks.advance();
            locks.reconciled(symbol, early);
            assert!(locks.uncertain("A"), "asked for too early");
            assert_eq!(locks.settles_next(), Some(3_100.));
            assert_eq!(locks.settle(3_099.), Vec::<String>::new());
            assert_eq!(locks.settle(3_100.), ["A"]);
            assert_eq!((locks.settles_next(), locks.settle(3_101.)), (None, vec![]));
            locks.reconciled(symbol, early);
            assert!(
                locks.uncertain("A"),
                "a late answer is still that early read's"
            );
            locks.reconciled(symbol, locks.token());
            assert!(!locks.uncertain("A"));
        }
    }

    #[test]
    fn a_newer_unknown_write_waits_its_own_time() {
        let mut locks = unknown(100.);
        locks.clock = 2_000.;
        locks.fence(Some(&["A".to_owned()]));
        assert_eq!(locks.settle(3_100.), Vec::<String>::new());
        assert_eq!(locks.settle(5_000.), ["A"]);
    }

    #[test]
    fn a_seal_without_a_usable_clock_keeps_the_wait_before_it() {
        let mut locks = unknown(100.);
        for clock in [f64::NAN, 50.] {
            locks.clock = clock;
            locks.fence(Some(&["A".to_owned()]));
            assert_eq!(locks.settles_next(), Some(3_100.));
        }
    }

    #[test]
    fn a_read_that_only_a_cancel_asked_for_waits_for_nothing() {
        let mut locks = OrderLocks::fencing_placements(true);
        locks.settle_ms = 3_000.;
        locks.mark_uncertain(Some(&["A".to_owned()]), false);
        assert_eq!(locks.settles_next(), None);
        // beside an unconfirmed order it takes nothing off that one's wait
        let mut locks = unknown(100.);
        locks.mark_uncertain(Some(&["A".to_owned()]), false);
        locks.reconciled(None, locks.token());
        assert!(locks.uncertain("A"));
        assert_eq!(locks.settles_next(), Some(3_100.));
    }

    #[cfg(feature = "order-command-proofs")]
    #[test]
    fn a_proof_of_the_order_itself_needs_no_wait() {
        for settled in [false, true] {
            let mut locks = OrderLocks::fencing_placements(true);
            locks.settle_ms = 3_000.;
            let amend = Command::AmendOrderWithSymbol {
                command: 1,
                id: "1".into(),
                symbol: "A".into(),
                price: Some(1.),
                amount: None,
            };
            (locks.admit_unscoped(&amend, &Store::default(), Admission::default())).unwrap();
            locks.settle_mark(1, true);
            if settled {
                assert_eq!(locks.settle(3_000.), ["A"]);
            }
            locks.reconciled_command(1, "A", locks.token());
            assert!(!locks.uncertain("A"), "settled {settled}");
        }
    }
}
