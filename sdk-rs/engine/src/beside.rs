//! What may be sent while an earlier write still has no answer (TEAL-1370, TEAL-1372). An adapter
//! that sends one command at a time describes each as a [`Work`] and asks here which may go next:
//! a close, a stop, a target or a cancel never waits for an opening that nobody answered.
use crate::client_order_id::is_from_grid;
use crate::engine::{Command, VenueAction};
use crate::model::{Order, OrderSide, OrderType, PlaceOrderOpts, TimeInForce};
use crate::{Store, order_minimum, whole_stop};

/// Commands under way at once: one that is waiting and three that passed it.
pub const MOST: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// New orders that can only close a position.
    Closes,
    /// Takes an order that only closes to another price, or gives a filled part its stop.
    Moves,
    /// Cancels the orders it names.
    Cancels,
    /// Cancels whatever is open in its markets.
    CancelsAll,
    /// Anything else. It waits for every write before it.
    Ordinary,
}

/// An order a command sends or has sent.
#[derive(Clone, Debug)]
pub struct Placed {
    symbol: String,
    side: OrderSide,
    kind: OrderType,
    amount: f64,
    closes: bool,
    /// The exchange itself never lets it close more than is open.
    enforced: bool,
    /// It sells coins already held on Spot, so the balance says how much is open.
    holding: bool,
    grids_stop: bool,
}

/// What one command does, in the terms the rules below need.
#[derive(Clone, Debug)]
pub struct Work {
    pub kind: Kind,
    orders: Vec<Placed>,
    symbols: Vec<String>,
    /// It is about the whole account, or about a market nobody can name.
    pub every_market: bool,
    /// Every order it places, changes or cancels, by ID and by client ID.
    ids: Vec<String>,
    /// Nothing may join it in its markets.
    pub holds: bool,
    /// It still has something to send after the answer it waits for.
    pub more: bool,
}

fn is_trigger(kind: OrderType) -> bool {
    matches!(kind, OrderType::StopLoss | OrderType::TakeProfit)
}

/// A market order is often sent, and so recorded, as an IOC limit; nothing else is sent as IOC.
fn asked_kind(sent: &Order) -> OrderType {
    if sent.kind == OrderType::Limit && sent.time_in_force == Some(TimeInForce::ImmediateOrCancel) {
        OrderType::Market
    } else {
        sent.kind
    }
}

fn row<'a>(store: &'a Store, id: &str) -> Option<&'a Order> {
    (store.order(id))
        .or_else(|| store.order_by_client_id(id))
        .or_else(|| store.lost_order(id))
}

impl Work {
    pub fn new(kind: Kind) -> Self {
        Self {
            kind,
            orders: vec![],
            symbols: vec![],
            every_market: false,
            ids: vec![],
            holds: false,
            more: true,
        }
    }

    /// Reads a command as it was asked for. `enforced` names the orders the exchange itself keeps
    /// from closing more than is open (`Capabilities::reduce_only_enforced`).
    pub fn of(
        command: &Command,
        store: &Store,
        enforced: &dyn Fn(&PlaceOrderOpts) -> bool,
    ) -> Self {
        let mut work = Self::new(Kind::Ordinary);
        match command {
            Command::PlaceOrders { orders, .. } => {
                for order in orders {
                    // A stop without a size is for the whole position.
                    let whole = is_trigger(order.kind) && order.amount == 0.;
                    let holding = sells_holding(store, order);
                    let closes = order.reduce_only == Some(true) || whole || holding;
                    work.places(order, closes, enforced(order) || holding);
                    if let Some(placed) = work.orders.last_mut() {
                        placed.holding = holding;
                    }
                    work.ids.extend(order.replaces_order_id.clone());
                }
                if !orders.is_empty() && work.orders.iter().all(|order| order.closes) {
                    let moves = orders.iter().any(|order| order.replaces_order_id.is_some());
                    work.kind = if moves { Kind::Moves } else { Kind::Closes };
                }
            }
            Command::CancelOrders { ids, .. } | Command::CancelOrdersWithoutStop { ids, .. } => {
                work.kind = Kind::Cancels;
                for id in ids {
                    work.names_row(store, id, None);
                }
            }
            Command::CancelOrdersWithSymbols { orders, .. } => {
                work.kind = Kind::Cancels;
                for order in orders {
                    work.names_row(store, &order.id, Some(&order.symbol));
                }
            }
            Command::CancelVisibleOrder { order, .. } => {
                work.kind = Kind::Cancels;
                work.touches(order);
            }
            Command::CancelSymbolOrders { symbol, .. } => {
                work.kind = Kind::CancelsAll;
                work.market(symbol);
            }
            Command::Venue {
                action: VenueAction::CancelAccountOrders,
                ..
            } => {
                work.kind = Kind::CancelsAll;
                work.every_market = true;
            }
            Command::AmendOrder { id, .. } => work.amends(store, id, None),
            Command::AmendOrderWithSymbol { id, symbol, .. }
            | Command::AmendOrderSize { id, symbol, .. } => work.amends(store, id, Some(symbol)),
            Command::CoverFilledPart { id, .. } => {
                work.kind = Kind::Moves;
                work.holds = true;
                work.names_row(store, id, None);
            }
            Command::SetLeverage { symbol, .. } | Command::SetMarginType { symbol, .. } => {
                work.market(symbol);
            }
            _ => {
                work.every_market = true;
                work.holds = true;
            }
        }
        work
    }

    pub fn market(&mut self, symbol: &str) {
        if !self.symbols.iter().any(|own| own == symbol) {
            self.symbols.push(symbol.into());
        }
    }

    pub fn names(&mut self, id: impl Into<String>) {
        let id = id.into();
        if !id.is_empty() && !self.ids.contains(&id) {
            self.ids.push(id);
        }
    }

    /// An order it places or still will.
    pub fn places(&mut self, order: &PlaceOrderOpts, closes: bool, enforced: bool) {
        self.market(&order.symbol);
        let client_id = order.client_order_id.as_deref();
        client_id.into_iter().for_each(|id| self.names(id));
        self.orders.push(Placed {
            symbol: order.symbol.clone(),
            side: order.side,
            kind: order.kind,
            amount: order.amount,
            closes,
            enforced,
            holding: false,
            grids_stop: order.kind == OrderType::StopLoss && client_id.is_some_and(is_from_grid),
        });
    }

    /// An order that it changes, or that it sent.
    pub fn sent(&mut self, order: &Order, store: &Store) {
        self.touches(order);
        let amount = store
            .market(&order.symbol)
            .map_or(order.remaining, |market| {
                order_minimum::per_contract(market, order.remaining)
            });
        self.orders.push(Placed {
            symbol: order.symbol.clone(),
            side: order.side,
            kind: asked_kind(order),
            amount,
            closes: order.reduce_only || order.close == Some(true),
            enforced: false,
            holding: false,
            grids_stop: false,
        });
    }

    /// An order that it cancels. Cancelling an entry can take its legs along, and the reverse.
    pub fn touches(&mut self, order: &Order) {
        self.market(&order.symbol);
        self.names(order.id.as_str());
        let others = [&order.client_order_id, &order.parent_id];
        for id in others.into_iter().flatten() {
            self.names(id.as_str());
        }
    }

    fn names_row(&mut self, store: &Store, id: &str, symbol: Option<&str>) {
        self.names(id);
        symbol.into_iter().for_each(|symbol| self.market(symbol));
        match row(store, id) {
            Some(order) => self.touches(order),
            None => self.every_market |= symbol.is_none(),
        }
    }

    fn amends(&mut self, store: &Store, id: &str, symbol: Option<&str>) {
        self.names_row(store, id, symbol);
        if let Some(order) = row(store, id) {
            self.sent(order, store);
            let sells = is_spot(store, &order.symbol) && order.side == OrderSide::Sell;
            let closes = sells || self.orders.iter().all(|order| order.closes);
            if is_trigger(order.kind) && closes {
                self.kind = Kind::Moves;
            }
        }
    }

    fn concerns(&self, symbol: &str) -> bool {
        self.every_market || self.symbols.iter().any(|own| own == symbol)
    }

    fn shares_market(&self, other: &Self) -> bool {
        self.every_market || self.symbols.iter().any(|symbol| other.concerns(symbol))
    }

    /// Whether this may be sent before every one of `others`, asked for first, has its answer.
    /// `same_market_cancels` lets a cancel do so in a market they are about.
    pub fn may_pass<'a>(
        &self,
        others: impl Iterator<Item = &'a Self> + Clone,
        store: &Store,
        same_market_cancels: bool,
    ) -> bool {
        others.clone().all(|other| {
            !self.ids.iter().any(|id| other.ids.contains(id))
                && match self.kind {
                    Kind::Ordinary => false,
                    Kind::Closes => (self.orders.iter())
                        .all(|order| !other.concerns(&order.symbol) || other.lets(order, store)),
                    Kind::Moves => !self.shares_market(other),
                    Kind::Cancels => {
                        !self.shares_market(other) || (same_market_cancels && !other.holds)
                    }
                    // What another still has to send would come after this, and stay.
                    Kind::CancelsAll => !self.shares_market(other) || !(other.more || other.holds),
                }
        }) && (self.kind != Kind::Closes
            || (0..self.orders.len()).all(|index| self.fits(index, others.clone(), store)))
    }

    /// Whether a closing order may be sent in a market this is about. A like order without a proven
    /// outcome could make it a second copy. A grid's stop never is: the grid sends a second one on
    /// purpose, when one too many does less harm than none (lead, 2026-12-30).
    fn lets(&self, order: &Placed, store: &Store) -> bool {
        // An order that rests could be cancelled with the rest when a cancel-all arrives late.
        let kept = self.kind != Kind::CancelsAll || order.kind == OrderType::Market;
        // In hedge mode an opening on this side is for the other position.
        let like = |own: &Placed| {
            own.symbol == order.symbol
                && own.side == order.side
                && own.kind == order.kind
                && (own.closes || !store.hedged())
        };
        !self.holds && kept && (order.grids_stop || !self.orders.iter().any(like))
    }

    /// Whether the position already shown is large enough for a closing order in a market that an
    /// unanswered write is about: anything more could only come from that write. Where the exchange
    /// does not hold an order to what is open, closes already on their way count against it.
    fn fits<'a>(
        &self,
        index: usize,
        others: impl Iterator<Item = &'a Self> + Clone,
        store: &Store,
    ) -> bool {
        let order = &self.orders[index];
        if !others.clone().any(|other| other.concerns(&order.symbol)) {
            return true;
        }
        let open = if order.holding {
            held(store, &order.symbol)
        } else if store.loaded().positions {
            whole_stop::closable(store, &[], &order.symbol, order.side, 0.)
        } else {
            0.
        };
        if open <= 0. {
            return false;
        }
        if order.enforced {
            return is_trigger(order.kind) || order.amount <= open * (1. + 1e-9);
        }
        let takes = |orders: &[Placed]| -> f64 {
            (orders.iter())
                .filter(|own| own.symbol == order.symbol && own.side == order.side)
                .filter(|own| !is_trigger(own.kind) && (own.closes || !store.hedged()))
                // A close without a size takes all there is.
                .map(|own| if own.amount > 0. { own.amount } else { open })
                .sum()
        };
        let under_way: f64 = others.map(|other| takes(&other.orders)).sum();
        let left = open - takes(&self.orders[..index]) - under_way;
        left > open * 1e-9 && order.amount <= left + open * 1e-9
    }
}

fn is_spot(store: &Store, symbol: &str) -> bool {
    (store.market(symbol)).is_some_and(|market| market.is_spot == Some(true))
}

/// A Spot order that only sells coins already held: at market, as a stop or a take profit, or
/// marked as a close. Spot holds no short, so the exchange never sells more than there is.
fn sells_holding(store: &Store, order: &PlaceOrderOpts) -> bool {
    let marked = order.reduce_only == Some(true) || order.close == Some(true);
    is_spot(store, &order.symbol)
        && order.side == OrderSide::Sell
        && !order.has_attached_legs()
        && (marked || order.kind == OrderType::Market || is_trigger(order.kind))
}

/// The coins of a Spot market that the account shows, in the order's own unit. 0 when unknown.
fn held(store: &Store, symbol: &str) -> f64 {
    let Some(market) = store.market(symbol) else {
        return 0.;
    };
    (store.currency_balances().into_iter().flatten())
        .find(|own| own.currency == market.base)
        .map_or(0., |own| {
            order_minimum::per_contract(market, own.balance.total)
        })
}

/// The queued command to send next beside those under way: the first close or stop that may pass
/// everything asked for before it, else the first of any kind. The last free place is for a close.
pub fn next(
    under_way: &[&Work],
    queue: &[&Work],
    store: &Store,
    same_market_cancels: bool,
) -> Option<usize> {
    let free = MOST.saturating_sub(under_way.len());
    let may = |index: usize| {
        let before = under_way.iter().chain(&queue[..index]).copied();
        queue[index].may_pass(before, store, same_market_cancels)
    };
    let closes = |index: &usize| queue[*index].kind == Kind::Closes;
    (free > 0)
        .then(|| (0..queue.len()).filter(closes).find(|index| may(*index)))
        .flatten()
        .or_else(|| {
            (free > 1)
                .then(|| (0..queue.len()).find(|index| may(*index)))
                .flatten()
        })
}

#[cfg(test)]
#[path = "beside_tests.rs"]
mod tests;
