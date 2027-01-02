//! Closes and stops beside an order without an answer. The fence holds every new order on that
//! symbol until a complete order read, which may take long or never come. An order that can only
//! close needs no order read: a fresh position read says how much is open, so it goes out with no
//! more than that. The host reads, hands the answer to `Engine::positions_read` and sends again.
use crate::model::{MarginType, Market, OrderSide, OrderType, PlaceOrderOpts, PositionSide};
use crate::order_locks::OrderLocks;
use crate::{Command, CommandId, Store, num, order_minimum};
use serde::Deserialize;

/// How long a read speaks for what is open, from when it was asked for.
pub(crate) const FRESH_MS: f64 = 2_000.;
pub(crate) const NOT_LISTED: &str = "Your position wasn’t loaded yet, so nothing was sent. Check the position, then close it again.";
/// The unconfirmed order may be a close itself, so a second one could open the other side.
pub(crate) const EARLIER_CLOSE: &str =
    "Your earlier close isn’t confirmed yet. Check your open orders before closing again.";
pub(crate) const NOTHING_OPEN: &str =
    "There is nothing left to close on this position. Nothing was sent.";

/// A `readPositions` answer and when it was asked for, on the engine's clock.
#[cfg_attr(test, derive(Clone))]
pub(crate) struct PositionsRead {
    asked_at: f64,
    /// How many writes had ended when it was asked for; `None`: this engine did not see it asked.
    writes: Option<u64>,
    answer: Answer,
    trust: Trust,
}

/// What a close may rely on, when it is not a read.
#[cfg_attr(test, derive(Clone))]
enum Trust {
    Read,
    /// What the store last listed, for a position's first stop.
    #[cfg(not(target_arch = "wasm32"))]
    FirstStop,
    /// What the store last listed, because the trader said so.
    Anyway,
}

/// What a close that went out has to say.
pub(crate) struct Told {
    pub symbol: String,
    /// The size asked and the size sent with its unit, when they differ.
    pub reduced: Option<(f64, f64, String)>,
    /// The unconfirmed order may still add to the position.
    pub may_grow: bool,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Clone))]
struct Answer {
    /// Symbols the read could not represent: unknown, never flat.
    skipped: Vec<String>,
    open: Vec<Open>,
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Clone))]
#[serde(rename_all = "camelCase")]
struct Open {
    symbol: String,
    side: PositionSide,
    contracts: f64,
    /// What an inverse position is worth. Older engines name neither this nor the next.
    notional: Option<f64>,
    margin_type: Option<MarginType>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Beside {
    /// Nothing new is known: the fence decides.
    Fenced,
    /// It only closes what is open, its size cut to that.
    Closes,
    EarlierClose,
    /// The close was pressed before its position was listed, and it may mean one of two.
    NotListed,
    NothingOpen,
}

impl PositionsRead {
    pub(crate) fn parse(asked_at: f64, body: &str) -> Option<Self> {
        let answer = serde_json::from_str(body).ok()?;
        Some(Self {
            asked_at,
            writes: None,
            answer,
            trust: Trust::Read,
        })
    }

    /// What `store` lists, for when no read came: for a position's first stop.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn for_first_stop(store: &Store, now: f64, writes: u64) -> Self {
        Self::listed(store, now, writes, Trust::FirstStop)
    }

    /// `writes`: how many have ended by now, as the store knows of them.
    fn listed(store: &Store, now: f64, writes: u64, trust: Trust) -> Self {
        let open = (store.positions().iter())
            .filter(|row| row.contracts != 0.)
            .map(|row| Open {
                symbol: row.symbol.clone(),
                side: row.side,
                contracts: row.contracts,
                notional: Some(row.notional),
                margin_type: row.margin_type,
            })
            .collect();
        Self {
            asked_at: now,
            writes: Some(writes),
            answer: Answer {
                skipped: Vec::new(),
                open,
            },
            trust,
        }
    }

    /// What an order like `order` can close, in the unit it is sized in; `None` when this read
    /// cannot tell.
    fn open(&self, locks: &OrderLocks, market: &Market, order: &PlaceOrderOpts) -> Option<f64> {
        let symbol = &order.symbol;
        if self.answer.skipped.contains(symbol)
            || locks.wrote_after(symbol, self.asked_at, self.writes)
        {
            return None;
        }
        let inverse = market.is_inverse == Some(true);
        let worth = |row: &Open| match inverse {
            true => row.notional.map(f64::abs),
            false => Some(row.contracts.abs()),
        };
        let open: Option<f64> = self.rows(order).map(worth).sum();
        open.map(|open| order_minimum::per_contract(market, open))
    }

    /// What the store lists, not what a read said.
    fn is_listed(&self) -> bool {
        !matches!(self.trust, Trust::Read)
    }

    /// The margin modes it names, for the test that reads an engine's own answer.
    #[cfg(test)]
    pub(crate) fn margin_types(&self) -> Vec<Option<MarginType>> {
        self.answer.open.iter().map(|row| row.margin_type).collect()
    }

    /// The positions `order` closes.
    fn rows(&self, order: &PlaceOrderOpts) -> impl Iterator<Item = &Open> {
        (self.answer.open.iter())
            .filter(move |row| row.symbol == order.symbol && row.side == closes(order.side))
    }
}

/// The last position read, and the positions the closes waiting for one were meant for.
#[derive(Default)]
pub(crate) struct Reads {
    pub last: Option<PositionsRead>,
    /// Until when a stop that can only close goes out as it was asked for: a read was tried for it.
    tried_until: Option<f64>,
    meant: Vec<Meant>,
    /// When each read was asked for, and how many writes had ended by then.
    asked: Vec<(f64, u64)>,
    /// `Venue::holds_both_margin_modes`.
    pub both_modes: bool,
    /// What the closes of the command just let by have to say.
    pub told: Vec<Told>,
    /// The one command the trader sends anyway: what is listed then counts for it, and for no other.
    pub anyway: Option<CommandId>,
}

/// The positions listed on one side of a symbol.
#[derive(Clone, PartialEq)]
struct Listed {
    any: bool,
    /// Their margin modes; empty: not known.
    modes: Vec<MarginType>,
}

impl Listed {
    fn beside(store: &Store, order: &PlaceOrderOpts) -> Self {
        let rows = || {
            store.positions().iter().filter(|row| {
                row.symbol == order.symbol && row.side == closes(order.side) && row.contracts != 0.
            })
        };
        Self {
            any: rows().next().is_some(),
            modes: rows().filter_map(|row| row.margin_type).collect(),
        }
    }
}

/// The positions that closes held back on one side of a symbol were meant for. A venue that keeps a
/// cross and an isolated position on one side may list one of them at a time.
struct Meant {
    symbol: String,
    side: OrderSide,
    /// What was listed when the first of these closes was held.
    listed: Listed,
    /// A later one saw others, and the answer does not say which close it is for.
    mixed: bool,
    /// When the last of them was held. After `WAIT_MS`, or once a read has judged them, the next close
    /// held without a read starts anew.
    at: f64,
    judged: bool,
}

/// No held close waits longer for its reads.
const WAIT_MS: f64 = 5_000.;
/// How long every close or stop held while nothing was listed for it stays meant for that: it is sent
/// again after one read, which takes `FRESH_MS` at most.
const RESENT_MS: f64 = FRESH_MS + 500.;

impl Meant {
    /// Whether the closes it stands for may still be sent again.
    fn counts(&self, now: f64) -> bool {
        let waits = if self.listed.any { WAIT_MS } else { RESENT_MS };
        now - self.at <= waits
    }
}

impl Reads {
    /// A position read goes out now.
    pub(crate) fn asking(&mut self, now: f64, writes: u64) {
        self.asked.retain(|(at, _)| now - at <= WAIT_MS);
        self.asked.push((now, writes));
    }

    /// The answer to the read a host asked for at `asked_at` or just after.
    pub(crate) fn answered(&mut self, asked_at: f64, read: Option<PositionsRead>) {
        let waits = if read.is_some() { RESENT_MS } else { WAIT_MS };
        self.tried_until = Some(asked_at + waits);
        self.last = read.map(|mut read| {
            let asked = self.asked.iter().find(|(at, _)| *at >= read.asked_at);
            read.writes = asked.map(|(_, writes)| *writes);
            read
        });
    }

    /// Whether a read was tried for the stops going out now.
    pub(crate) fn tried(&self, now: f64) -> bool {
        self.tried_until.is_some_and(|until| now <= until)
    }

    pub(crate) fn forget(&mut self) {
        self.last = None;
        self.tried_until = None;
    }

    /// The last read, while it speaks for what is open.
    fn fresh(&self, now: f64) -> Option<&PositionsRead> {
        let fresh = |read: &&PositionsRead| (0. ..=FRESH_MS).contains(&(now - read.asked_at));
        self.last.as_ref().filter(fresh)
    }

    fn meant(&self, order: &PlaceOrderOpts) -> Option<usize> {
        (self.meant.iter())
            .position(|meant| meant.symbol == order.symbol && meant.side == order.side)
    }

    /// `orders` are refused for now: the read that lets them out has to find the positions listed.
    /// `judged`: a read was there and did not let them out. One it could not judge, as it is older
    /// than a write, is for the next read.
    fn hold(&mut self, store: &Store, orders: &[PlaceOrderOpts], judged: bool, now: f64) {
        for order in orders {
            let listed = Listed::beside(store, order);
            let known = self.meant(order).map(|at| &mut self.meant[at]);
            match known {
                Some(meant) if meant.counts(now) && (judged || !meant.judged) => {
                    if judged {
                        meant.judged = true;
                    } else {
                        meant.mixed |= meant.listed != listed;
                        meant.at = now;
                    }
                }
                known => {
                    let new = Meant {
                        symbol: order.symbol.clone(),
                        side: order.side,
                        listed,
                        mixed: false,
                        at: now,
                        judged: false,
                    };
                    match known {
                        Some(meant) => *meant = new,
                        None => self.meant.push(new),
                    }
                }
            }
        }
    }

    /// `orders` went out: what comes next is meant for what is listed then.
    fn sent(&mut self, orders: &[PlaceOrderOpts]) {
        for order in orders {
            if let Some(at) = self.meant(order) {
                self.meant.swap_remove(at);
            }
        }
    }

    /// Whether `read` shows the position `order` was meant for: the one listed when it was held, or
    /// now if it never was.
    fn finds(
        &self,
        store: &Store,
        read: &PositionsRead,
        order: &PlaceOrderOpts,
        now: f64,
    ) -> Result<(), Beside> {
        let held = self.meant(order).map(|at| &self.meant[at]);
        let held = held.filter(|meant| meant.counts(now));
        let listed = held.map_or_else(|| Listed::beside(store, order), |held| held.listed.clone());
        let mut found = read.rows(order).filter_map(|row| row.margin_type);
        if held.is_some_and(|held| held.mixed)
            || !listed.modes.is_empty() && found.any(|mode| !listed.modes.contains(&mode))
        {
            return Err(Beside::Fenced);
        }
        // A stop has to get out, so only a close waits for its position to be listed.
        let unknown = self.both_modes && !listed.any && trades_now(order);
        if unknown && read.rows(order).next().is_some() {
            return Err(Beside::NotListed);
        }
        Ok(())
    }

    /// Closes pressed too early were refused. Each stays meant for nothing listed until the host's one
    /// resend has come, however many wait on the same side; after that, one is pressed for what is listed then.
    fn not_listed(&mut self, store: &Store, orders: &[PlaceOrderOpts], now: f64) {
        for order in orders {
            if !(self.meant(order)).is_some_and(|at| self.meant[at].counts(now)) {
                self.hold(store, std::slice::from_ref(order), false, now);
            }
        }
    }
}

/// The side of the positions an order on `side` closes.
fn closes(side: OrderSide) -> PositionSide {
    match side {
        OrderSide::Sell => PositionSide::Long,
        OrderSide::Buy => PositionSide::Short,
    }
}

/// Whether the fence lets `command` by on what the last read says, cutting its orders to what is
/// open.
// Out of line: one copy for every venue (wasm size budget).
#[inline(never)]
pub(crate) fn beside(
    store: &Store,
    locks: &OrderLocks,
    command: &mut Command,
    reads: &mut Reads,
    now: f64,
) -> Beside {
    let Command::PlaceOrders { command, orders } = command else {
        return Beside::Fenced;
    };
    let anyway = reads.anyway.take_if(|id| *id == *command).is_some();
    if locks.contains(*command)
        || orders.iter().any(|order| order.reduce_only != Some(true))
        || !orders.iter().any(|order| locks.holds(&order.symbol))
    {
        return Beside::Fenced;
    }
    match sizes(store, locks, orders, reads, now, anyway) {
        Ok(sizes) => {
            for (order, size) in orders.iter_mut().zip(sizes) {
                let market = store.market(&order.symbol);
                let reduced = market.filter(|_| size < order.amount).map(|market| {
                    let unit = match market.is_inverse {
                        Some(true) => &market.quote,
                        _ => &market.base,
                    };
                    let worth = |amount| order_minimum::worth(market, amount);
                    (worth(order.amount), worth(size), unit.clone())
                });
                let may_grow =
                    trades_now(order) && !locks.never_trades(&order.symbol, other(order.side));
                if reduced.is_some() || may_grow {
                    reads.told.push(Told {
                        symbol: order.symbol.clone(),
                        reduced,
                        may_grow,
                    });
                }
                order.amount = size;
            }
            reads.sent(orders);
            Beside::Closes
        }
        Err(said) => {
            if said == Beside::Fenced {
                let judged = reads.fresh(now).is_some();
                reads.hold(store, orders, judged, now);
            }
            if said == Beside::NotListed {
                reads.not_listed(store, orders, now);
            }
            said
        }
    }
}

/// A Spot sell beside an unconfirmed order, where it can only sell coins the account has: it opens
/// nothing and the exchange refuses what is not there, so nothing needs reading. What is left is to
/// sell twice. `None` for any other command.
#[inline(never)]
pub(crate) fn spot_sells(
    store: &Store,
    locks: &OrderLocks,
    command: &Command,
    reads: &mut Reads,
) -> Option<Beside> {
    let Command::PlaceOrders { command, orders } = command else {
        return None;
    };
    let sells = |order: &PlaceOrderOpts| {
        order.side == OrderSide::Sell
            && (store.market(&order.symbol)).is_some_and(|market| market.is_spot == Some(true))
    };
    if locks.contains(*command)
        || orders.is_empty()
        || !orders.iter().all(sells)
        || !orders.iter().any(|order| locks.holds(&order.symbol))
    {
        return None;
    }
    let anyway = reads.anyway.take_if(|id| *id == *command).is_some();
    let free = |order: &PlaceOrderOpts| anyway || locks.only_buys(&order.symbol);
    Some(if orders.iter().all(free) {
        Beside::Closes
    } else {
        Beside::EarlierClose
    })
}

fn other(side: OrderSide) -> OrderSide {
    match side {
        OrderSide::Sell => OrderSide::Buy,
        OrderSide::Buy => OrderSide::Sell,
    }
}

/// How much of each order may go out, or why none does.
fn sizes(
    store: &Store,
    locks: &OrderLocks,
    orders: &[PlaceOrderOpts],
    reads: &Reads,
    now: f64,
    anyway: bool,
) -> Result<Vec<f64>, Beside> {
    let listed = anyway.then(|| PositionsRead::listed(store, now, locks.writes, Trust::Anyway));
    let read = listed.as_ref().or_else(|| reads.fresh(now));
    let read = read.ok_or(Beside::Fenced)?;
    let mut sizes: Vec<f64> = Vec::with_capacity(orders.len());
    for order in orders {
        let market = (store.market(&order.symbol)).filter(|market| market.is_spot != Some(true));
        let market = market.ok_or(Beside::Fenced)?;
        let mut open = (read.open(locks, market, order)).ok_or(Beside::Fenced)?;
        let trusted = match &read.trust {
            Trust::Read => {
                reads.finds(store, read, order, now)?;
                true
            }
            #[cfg(not(target_arch = "wasm32"))]
            Trust::FirstStop => first_stop(store, order),
            Trust::Anyway => true,
        };
        if !trusted {
            return Err(Beside::Fenced);
        }
        // A stop waits beside the closes; a market or limit order takes its part now.
        if open > 0. && trades_now(order) {
            if !anyway && !locks.never_trades(&order.symbol, order.side) {
                return Err(Beside::EarlierClose);
            }
            let taken: f64 = (orders.iter().zip(&sizes))
                .filter(|(other, _)| {
                    trades_now(other) && other.symbol == order.symbol && other.side == order.side
                })
                .map(|(_, size)| size)
                .sum();
            open = num::significant15(open - taken);
            if open <= 0. {
                return Err(Beside::NothingOpen);
            }
        }
        if open <= 0. {
            // The unconfirmed order may still open what this one is for.
            return Err(if locks.never_trades(&order.symbol, other(order.side)) {
                Beside::NothingOpen
            } else {
                Beside::Fenced
            });
        }
        // One that rests would stay too small if the unconfirmed order still adds to the position.
        if order.kind != OrderType::Market
            && order.amount > open
            && matches!(read.trust, Trust::Read)
            && !locks.never_trades(&order.symbol, other(order.side))
        {
            return Err(Beside::Fenced);
        }
        // Zero is a whole-position stop's own size.
        // After no read the position may have grown unseen: a first stop is not cut without a word.
        let is_first_stop = read.is_listed() && !anyway;
        sizes.push(if order.amount <= open || is_first_stop {
            order.amount
        } else {
            let whole = num::floor_to_step(open, market.precision.amount);
            if whole > 0. { whole } else { open }
        });
    }
    Ok(sizes)
}

/// `order` is a stop, and none rests on its side yet.
#[cfg(not(target_arch = "wasm32"))]
fn first_stop(store: &Store, order: &PlaceOrderOpts) -> bool {
    order.kind == OrderType::StopLoss
        && !(store.orders().iter()).any(|own| {
            own.kind == OrderType::StopLoss
                && own.status == crate::model::OrderStatus::Open
                && own.symbol == order.symbol
                && own.side == order.side
        })
}

fn trades_now(order: &PlaceOrderOpts) -> bool {
    matches!(order.kind, OrderType::Market | OrderType::Limit)
}

#[cfg(test)]
#[path = "close_read_tests.rs"]
mod tests;
