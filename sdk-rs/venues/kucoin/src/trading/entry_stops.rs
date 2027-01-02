//! The stop loss and take profit of a market entry, sent as orders of their own that close the whole
//! position (TEAL-1543). The ones KuCoin makes from `st-orders` carry the entry's size: they close only
//! part of a position that grew, and KuCoin cancels them when it shrank.
use super::*;
use safe_cex_engine::log::code;
use safe_cex_engine::protective_amend::{attached_leg_refusal, fresh_reference};
use safe_cex_engine::{Level, Store};

/// How long a list of positions may be behind an order, and KuCoin behind a stop it cancels.
pub(super) const SETTLE_MS: f64 = 3_000.0;
/// A list of positions older than this decides nothing.
pub(super) const LISTED_MS: f64 = 15_000.0;
const MOST: usize = 64;

#[derive(Clone)]
pub(super) enum Part {
    /// `late` ones follow the fill of an entry that turns the position around.
    Leg {
        kind: OrderType,
        late: bool,
    },
    Entry,
    Filled {
        id: String,
        polls: u8,
    },
}

struct Entry {
    client_order_id: String,
    symbol: String,
    side: OrderSide,
    legs: Vec<(OrderType, String)>,
    /// What is placed only once the entry has closed the `opposite` position.
    late: Vec<PlaceOrderOpts>,
    opposite: f64,
    /// When the entry and every leg so far were known to be accepted.
    settled: Option<f64>,
}
/// A stop or take profit KuCoin made for an entry, and that fired.
struct Fired {
    id: String,
    symbol: String,
    side: OrderSide,
    kind: OrderType,
    at: f64,
}
#[derive(Default)]
pub(crate) struct State {
    entries: VecDeque<Entry>,
    fired: VecDeque<Fired>,
    /// When an order last may have changed a symbol's position.
    pub(super) moved: HashMap<String, f64>,
}

fn word(kind: OrderType) -> &'static str {
    if kind == OrderType::TakeProfit {
        "take profit"
    } else {
        "stop loss"
    }
}
fn words(kinds: impl Iterator<Item = OrderType>) -> String {
    kinds.map(word).collect::<Vec<_>>().join(" and ")
}
pub(super) fn bounded<T>(list: &mut VecDeque<T>, item: T) {
    list.push_back(item);
    if list.len() > MOST {
        list.pop_front();
    }
}
/// What is open on the side an order of `side` closes, in coins.
pub(crate) fn open_for(store: &Store, symbol: &str, side: OrderSide) -> f64 {
    let closes = if side == OrderSide::Sell {
        PositionSide::Long
    } else {
        PositionSide::Short
    };
    store
        .positions()
        .iter()
        .filter(|position| position.symbol == symbol && position.side == closes)
        .map(|position| position.contracts)
        .sum()
}
fn rests(store: &Store, symbol: &str, side: OrderSide, kind: OrderType) -> bool {
    store.orders().iter().any(|order| {
        order.symbol == symbol
            && order.side == side
            && order.kind == kind
            && (order.reduce_only || order.close == Some(true))
    })
}
pub(super) fn fields(symbol: &str) -> Vec<(&'static str, safe_cex_engine::Value)> {
    vec![("symbol", symbol.into())]
}

impl Kucoin {
    fn entry(&mut self, client: &str) -> Option<&mut Entry> {
        let entries = &mut self.trading.entry_stops.entries;
        entries.iter_mut().find(|e| e.client_order_id == client)
    }

    /// An order of this symbol was answered or filled.
    pub(crate) fn entry_position_moved(&mut self, symbol: &str, now: f64) {
        let moved = &mut self.trading.entry_stops.moved;
        moved.insert(symbol.into(), now);
    }

    /// When the list of positions was asked for, while it is current. Every push about a position
    /// marks the list incomplete until the next read, but keeps it current.
    pub(super) fn positions_asked(&self, store: &Store) -> Option<f64> {
        let loaded = store.loaded();
        (self.account.mode_known && loaded.positions && !loaded.positions_stale)
            .then(|| store.positions_requested_at())
            .flatten()
    }

    fn entry_position_known(&self, cx: &Cx<'_, Pending>, symbol: &str) -> bool {
        let moved = self.trading.entry_stops.moved.get(symbol);
        self.positions_asked(cx.store).is_some_and(|asked| {
            cx.now - asked <= LISTED_MS && moved.is_none_or(|at| asked >= at + SETTLE_MS)
        })
    }

    /// The steps of a market entry whose legs are orders of their own; None for one that goes out with
    /// its legs attached. Without a position the legs go first, so a refused one leaves nothing open.
    pub(super) fn entry_steps(
        &mut self,
        cx: &Cx<'_, Pending>,
        order: &PlaceOrderOpts,
    ) -> Result<Option<Vec<Step>>, String> {
        if order.kind != OrderType::Market
            || order.stop_loss.is_none() && order.take_profit.is_none()
            || order.reduce_only == Some(true)
            || order.close == Some(true)
            || order.attached_stop_scope == Some(AttachedStopScope::Order)
            || !self.entry_position_known(cx, &order.symbol)
        {
            return Ok(None);
        }
        let Some(market) = cx.store.market(&order.symbol) else {
            return Ok(None);
        };
        let closing = order.side.opposite();
        let step = market.precision.amount;
        let open = whole_stop::closable(cx.store, &[], &order.symbol, closing, step);
        let flips = open < 0.0;
        // A leg that closes everything would loosen or double what protects a position already open.
        if open > 0.0 || flips && order.amount <= -open {
            return Ok(None);
        }
        let source = order.tp_trigger_type.or(order.sl_trigger_type);
        let last = StopTriggerType::LastPrice;
        let reference = |source| fresh_reference(cx.store, &order.symbol, source, cx.now);
        if reference(source.unwrap_or(last)).is_none() {
            return Ok(None);
        }
        let tick = |price: f64| num::adjust(price, market.precision.price);
        let rounded = PlaceOrderOpts {
            stop_loss: order.stop_loss.map(tick),
            take_profit: order.take_profit.map(tick),
            sl_trigger_type: source,
            tp_trigger_type: source,
            ..order.clone()
        };
        // KuCoin accepts a passed trigger and then cancels it, so it is refused here.
        if let Some(reason) = attached_leg_refusal(&rounded, (last, last), reference) {
            return Err(reason);
        }
        let plain = PlaceOrderOpts {
            stop_loss: None,
            take_profit: None,
            sl_trigger_type: None,
            tp_trigger_type: None,
            ..order.clone()
        };
        let legs: Vec<PlaceOrderOpts> = [
            (OrderType::StopLoss, order.stop_loss),
            (OrderType::TakeProfit, order.take_profit),
        ]
        .into_iter()
        .filter_map(|(kind, level)| {
            Some(PlaceOrderOpts {
                kind,
                side: closing,
                amount: 0.0,
                price: None,
                trigger_price: Some(level?),
                trigger_type: source,
                reduce_only: Some(true),
                time_in_force: None,
                client_order_id: None,
                ..plain.clone()
            })
        })
        .collect();
        let mut entry = self.format_placement(cx, &plain, None)?;
        let client = entry
            .receipt
            .as_ref()
            .map(|receipt| receipt.identity.clone())
            .ok_or("KuCoin order identity unavailable")?;
        entry.call = Call::EntryStops {
            entry: client.clone(),
            symbol: order.symbol.clone(),
            part: Part::Entry,
        };
        let mut steps = if flips {
            vec![]
        } else {
            self.entry_legs(cx, &client, &legs, false)?
        };
        steps.push(entry);
        bounded(
            &mut self.trading.entry_stops.entries,
            Entry {
                client_order_id: client,
                symbol: order.symbol.clone(),
                side: order.side,
                legs: vec![],
                late: if flips { legs } else { vec![] },
                opposite: (-open).max(0.0),
                settled: None,
            },
        );
        Ok(Some(steps))
    }

    fn entry_legs(
        &mut self,
        cx: &Cx<'_, Pending>,
        client: &str,
        legs: &[PlaceOrderOpts],
        late: bool,
    ) -> Result<Vec<Step>, String> {
        let mut steps = vec![];
        for leg in legs {
            let mut step = self.format_placement(cx, leg, None)?;
            step.call = Call::EntryStops {
                entry: client.into(),
                symbol: leg.symbol.clone(),
                part: Part::Leg {
                    kind: leg.kind,
                    late,
                },
            };
            steps.push(step);
        }
        Ok(steps)
    }

    /// Right before a step goes out. An entry does not follow a leg that has ended already.
    pub(super) fn entry_step_ready(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
    ) -> Result<(), String> {
        let Call::EntryStops {
            entry: client,
            symbol,
            part: Part::Entry,
        } = &request.step.call
        else {
            return Ok(());
        };
        let entries = &self.trading.entry_stops.entries;
        let Some(entry) = entries.iter().find(|e| e.client_order_id == *client) else {
            return Ok(());
        };
        if let Some((kind, _)) = entry
            .legs
            .iter()
            .find(|(_, id)| self.account.terminal.contains(id))
        {
            return Err(format!(
                "Your {symbol} order was not sent, because its {} is no longer open. Check its \
                 price and try again.",
                word(*kind)
            ));
        }
        if !entry.late.is_empty() && !request.retried {
            let message = format!(
                "Your {symbol} order turns your position around. The stops and take profits of \
                 your old position end with it. KuCoin gets the new {} right after the order fills.",
                words(entry.late.iter().map(|leg| leg.kind))
            );
            cx.event(Level::Warn, code::ENTRY_STOP, message, fields(symbol));
        }
        Ok(())
    }

    /// KuCoin accepted a leg or the entry as order `id`.
    pub(super) fn entry_step_placed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        call: &Call,
        id: &str,
    ) {
        let Call::EntryStops {
            entry: client,
            symbol,
            part,
        } = call
        else {
            return;
        };
        let now = cx.now;
        match part {
            Part::Leg { kind, late } => {
                if let Some(entry) = self.entry(client) {
                    entry.legs.push((*kind, id.into()));
                    if *late {
                        entry.settled = Some(now);
                    }
                } else if !*late {
                    // The entry ended unfilled while this leg was on its way.
                    self.entry_leg_cancel(cx, symbol, *kind, id);
                }
            }
            Part::Entry => {
                let Some(entry) = self.entry(client) else {
                    return;
                };
                entry.settled = Some(now);
                if !entry.late.is_empty() {
                    let step = self.entry_fill_read(cx, client, symbol, id, 0);
                    let job = self.trading.jobs.get_mut(&command).unwrap();
                    job.steps.push_front(step);
                }
            }
            Part::Filled { .. } => {}
        }
    }

    fn entry_fill_read(
        &self,
        cx: &Cx<'_, Pending>,
        client: &str,
        symbol: &str,
        id: &str,
        polls: u8,
    ) -> Step {
        Step {
            receipt: None,
            method: Method::Get,
            path: order_path(id, &api_symbol(cx.store, symbol)),
            body: None,
            call: Call::EntryStops {
                entry: client.into(),
                symbol: symbol.into(),
                part: Part::Filled {
                    id: id.into(),
                    polls,
                },
            },
        }
    }

    /// The entry as KuCoin has it: once it has ended and turned the position around, its legs follow.
    pub(super) fn entry_fill_read_back(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        call: &Call,
        order: &FinalOrder<'_>,
    ) -> Result<f64, String> {
        let Call::EntryStops {
            entry: client,
            symbol,
            part: Part::Filled { id, polls },
        } = call
        else {
            return Ok(20.0);
        };
        // An entry KuCoin cancelled unfilled has no legs to place; that was told already.
        let Some(entry) = self.entry(client) else {
            return Ok(20.0);
        };
        if order.id != id {
            return Err("KuCoin answered for another order".into());
        }
        if order.is_active != Some(false) {
            if *polls >= 30 {
                return Err("KuCoin did not confirm the fill".into());
            }
            let step = self.entry_fill_read(cx, client, symbol, id, polls + 1);
            let job = self.trading.jobs.get_mut(&command).unwrap();
            job.steps.push_front(step);
            return Ok(100.0);
        }
        let filled = order
            .filled()
            .ok_or("KuCoin did not say how much was filled")?;
        let legs = entry.late.clone();
        if filled <= entry.opposite {
            let message = format!(
                "Your {symbol} order filled only partly, so we did not place its {}. Check your \
                 position and its stop.",
                words(legs.iter().map(|leg| leg.kind))
            );
            self.entry_forget(client);
            cx.event(Level::Warn, code::ENTRY_STOP, message, fields(symbol));
            return Ok(20.0);
        }
        let steps = self.entry_legs(cx, client, &legs, true)?;
        if let Some(entry) = self.entry(client) {
            entry.late.clear();
        }
        let job = self.trading.jobs.get_mut(&command).unwrap();
        for step in steps.into_iter().rev() {
            job.steps.push_front(step);
        }
        Ok(20.0)
    }

    /// A leg, the entry or the read of its fill failed. Returns when the command goes on.
    pub(super) fn entry_step_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        status: u16,
        mut error: VenueError,
    ) -> f64 {
        let Call::EntryStops {
            entry: client,
            symbol,
            part,
        } = &request.step.call
        else {
            return 20.0;
        };
        let refused = matches!(error.outcome, Some(Outcome::Rejected | Outcome::NotSent));
        let mut keep_legs = false;
        match part {
            Part::Leg { kind, late: false } => {
                let word = word(*kind);
                error.message = if refused {
                    format!(
                        "Your {symbol} order was not sent, because its {word} was refused: {}",
                        error.message
                    )
                } else {
                    format!(
                        "Your {symbol} order was not sent, because KuCoin didn’t confirm its \
                         {word}. The {word} may still be open. Check your open orders."
                    )
                };
                self.entry_ended_unfilled(cx, client);
            }
            Part::Leg { kind, late: true } => {
                keep_legs = true;
                let word = word(*kind);
                error.message = if refused {
                    safe_cex_engine::error::with_detail(
                        &format!(
                            "Your {symbol} order went through, but its {word} was not placed. \
                             Check your position and its stop."
                        ),
                        &error.message,
                    )
                } else {
                    format!(
                        "Your {symbol} order went through, but its {word} was not confirmed. \
                         Check your position and its stop."
                    )
                };
            }
            Part::Entry if refused => self.entry_ended_unfilled(cx, client),
            Part::Entry => {
                if let Some(entry) = self.entry(client) {
                    let placed = words(entry.legs.iter().map(|(kind, _)| *kind));
                    let late = words(entry.late.iter().map(|leg| leg.kind));
                    error.message = if late.is_empty() {
                        format!(
                            "KuCoin didn’t confirm your {symbol} order. Its {placed} may still be \
                             open. Check your position and open orders before trying again."
                        )
                    } else {
                        format!(
                            "KuCoin didn’t confirm your {symbol} order, so we did not place its \
                             {late}. Check your position and its stop."
                        )
                    };
                }
            }
            Part::Filled { id, polls } => {
                // A failed read counts for ten, so a few end the wait.
                if *polls < 30 && self.entry(client).is_some() {
                    let step = self.entry_fill_read(cx, client, symbol, id, polls + 10);
                    let job = self.trading.jobs.get_mut(&request.command).unwrap();
                    job.steps.push_front(step);
                    return 100.0;
                }
                let late = self
                    .entry(client)
                    .map(|entry| words(entry.late.iter().map(|leg| leg.kind)))
                    .filter(|late| !late.is_empty())
                    .unwrap_or_else(|| "stop".into());
                error.message = safe_cex_engine::error::with_detail(
                    &format!(
                        "Your {symbol} order went through, but we did not place its {late}. \
                         Check your position and its stop."
                    ),
                    &error.message,
                );
                self.entry_forget(client);
            }
        }
        self.fail_step(cx, request.command, status, error);
        let job = self.trading.jobs.get_mut(&request.command).unwrap();
        // The other late leg still goes out; nothing else of the command does.
        job.steps.retain(|step| {
            keep_legs && matches!(&step.call, Call::EntryStops { entry, .. } if entry == client)
        });
        20.0
    }

    fn entry_forget(&mut self, client: &str) -> Option<Entry> {
        let entries = &mut self.trading.entry_stops.entries;
        let index = entries.iter().position(|e| e.client_order_id == client)?;
        entries.remove(index)
    }

    /// The entry never opened anything: exactly the legs placed for it are cancelled.
    fn entry_ended_unfilled(&mut self, cx: &mut Cx<'_, Pending>, client: &str) {
        let Some(entry) = self.entry_forget(client) else {
            return;
        };
        for (kind, id) in &entry.legs {
            if !self.account.terminal.contains(id) {
                self.entry_leg_cancel(cx, &entry.symbol, *kind, id);
            }
        }
    }

    /// Every event of an order on the account's stream.
    pub(crate) fn entry_order_seen(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        event: &str,
        client: Option<&str>,
        order: &Order,
    ) {
        let filled = self.account_order_filled(&order.id) > 0.0;
        if filled {
            self.entry_position_moved(&order.symbol, cx.now);
        }
        let client = client.filter(|id| !id.is_empty());
        if let Some(client) = client {
            if filled {
                self.trading.fit_stops.entry_filled(client, order);
                let now = cx.now;
                if let Some(entry) = self.entry(client) {
                    entry.settled.get_or_insert(now);
                }
            } else if event == "canceled" {
                self.entry_ended_unfilled(cx, client);
            }
            return;
        }
        let fired = &mut self.trading.entry_stops.fired;
        if event == "canceled" && !filled {
            // One KuCoin cancelled as it fired is told at once.
            fired.retain(|leg| leg.id != order.id);
        }
        // KuCoin's event has neither the client ID nor the reduce-only flag; the listed order has both.
        if event == "triggered"
            && let Some(listed) = cx.store.order(&order.id)
            && listed
                .client_order_id
                .as_deref()
                .is_none_or(|client| client.is_empty() || client.starts_with(fit_stops::FITTED))
            && listed.reduce_only
            && listed.close != Some(true)
            && matches!(listed.kind, OrderType::StopLoss | OrderType::TakeProfit)
            && (listed.kind == OrderType::StopLoss
                || rests(cx.store, &listed.symbol, listed.side, OrderType::StopLoss))
            && fired.iter().all(|leg| leg.id != order.id)
        {
            let leg = Fired {
                id: listed.id.clone(),
                symbol: listed.symbol.clone(),
                side: listed.side,
                kind: listed.kind,
                at: cx.now,
            };
            bounded(fired, leg);
        }
    }

    /// After every list of positions: a position left without the stop its entry came with is told.
    pub(crate) fn entry_stops_check(&mut self, cx: &mut Cx<'_, Pending>) {
        let state = &mut self.trading.entry_stops;
        if state.entries.is_empty() && state.fired.is_empty() || !whole_stop::is_known(cx.store) {
            return;
        }
        let Some(asked) = cx.store.positions_requested_at() else {
            return;
        };
        let store = &*cx.store;
        let terminal = &self.account.terminal;
        let mut told = vec![];
        state.entries.retain(|entry| {
            let Some(settled) = entry.settled.filter(|_| entry.late.is_empty()) else {
                return true;
            };
            if asked < settled + SETTLE_MS {
                return true;
            }
            let closing = entry.side.opposite();
            let lost: Vec<OrderType> = entry
                .legs
                .iter()
                .filter(|(kind, id)| {
                    terminal.contains(id) && !rests(store, &entry.symbol, closing, *kind)
                })
                .map(|(kind, _)| *kind)
                .collect();
            if !lost.is_empty() && open_for(store, &entry.symbol, closing) > 0.0 {
                told.push((
                    entry.symbol.clone(),
                    format!(
                        "Your {} position is still open, but without its {}. Check your position \
                         and its stop.",
                        entry.symbol,
                        words(lost.into_iter())
                    ),
                ));
            }
            false
        });
        state.fired.retain(|leg| {
            if asked < leg.at + SETTLE_MS {
                return true;
            }
            let open = open_for(store, &leg.symbol, leg.side);
            if open > 0.0 && !rests(store, &leg.symbol, leg.side, OrderType::StopLoss) {
                let base = store.market(&leg.symbol).map_or("", |m| m.base.as_str());
                told.push((
                    leg.symbol.clone(),
                    format!(
                        "Your {} {} closed only its own size. Your position of {} {base} is still \
                         open without a stop. Check your position and its stop.",
                        leg.symbol,
                        word(leg.kind),
                        num::format(num::significant15(open))
                    ),
                ));
            }
            false
        });
        for (symbol, message) in told {
            cx.event(Level::Warn, code::ENTRY_STOP, message, fields(&symbol));
        }
    }
}
