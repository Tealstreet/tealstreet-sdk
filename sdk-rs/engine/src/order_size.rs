//! An order sized in what the trader reads, instead of the venue's own `amount` (TEAL-1400).
//! `amount` keeps its meaning everywhere; a sized order leaves it out and carries `size`. The
//! engine turns `size` into the venue's units once, here, and says what was sent. An opening order
//! is rounded down, never larger than entered; one that only reduces goes to the nearest step, as
//! `sendableOrderSize` does, so a stop or close is never cut short. A size too small to send is
//! judged by the rule plain amounts have, `order_minimum`.
use crate::error::VenueError;
use crate::held_openings::Held;
use crate::model::{Market, OrderSide, OrderType, PlaceOrderOpts, PositionSide};
use crate::order_minimum::{
    OrderMinimum, SizeRules, closing, protective, refusal, resting_closing, worth,
};
use crate::store::Store;
use crate::{Command, CommandId};
use serde::{Deserialize, Deserializer, de};
use serde_json::value::RawValue;

/// `{unit: "base" | "quote", value}` or `{unit: "position"}`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OrderSize {
    /// Coins, on a linear market.
    Base(f64),
    /// Quote currency, on an inverse market: its contract is a fixed amount of it, so a coin
    /// size would move with the price before it is sent.
    Quote(f64),
    /// The whole position a reduce-only order or a protective stop closes.
    Position,
}

impl<'de> Deserialize<'de> for OrderSize {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct SizeIn {
            unit: String,
            #[serde(default)]
            value: Option<f64>,
        }
        let size = SizeIn::deserialize(deserializer)?;
        match (size.unit.as_str(), size.value) {
            ("base", Some(value)) => Ok(Self::Base(value)),
            ("quote", Some(value)) => Ok(Self::Quote(value)),
            ("position", None) => Ok(Self::Position),
            _ => Err(de::Error::custom(
                "size takes a base or quote value, or unit position without one",
            )),
        }
    }
}

/// One order of a command, with its `size` when it has one. Its `amount` is then not a number
/// until [`resolve`] fills it in, so an order that skipped that is refused, never sent.
#[derive(Clone, Debug, PartialEq)]
pub struct SizedOrder {
    pub order: PlaceOrderOpts,
    pub size: Option<OrderSize>,
}

/// The orders of a `placeOrders` command that names a `size`. Each goes through the one parser
/// plain orders use, with an `amount` put in for it: a second parser would grow every build.
#[inline(never)]
pub(crate) fn decode_orders(json: &str) -> Result<(u32, Vec<SizedOrder>), serde_json::Error> {
    #[derive(Deserialize)]
    struct Rows<'a> {
        command: u32,
        #[serde(borrow)]
        orders: Vec<&'a RawValue>,
    }
    #[derive(Deserialize)]
    struct Sizes {
        size: Option<OrderSize>,
        amount: Option<de::IgnoredAny>,
    }
    let Rows { command, orders } = serde_json::from_str(json)?;
    let mut sized = Vec::with_capacity(orders.len());
    for row in orders {
        let row = row.get();
        let Sizes { size, amount } = serde_json::from_str(row)?;
        let order = match (size, amount) {
            (None, _) => serde_json::from_str(row)?,
            (Some(_), Some(_)) => {
                return Err(de::Error::custom(
                    "an order takes a size or an amount, not both",
                ));
            }
            (Some(_), None) => {
                let fields = row.strip_prefix('{').unwrap_or_default();
                let mut order: PlaceOrderOpts =
                    serde_json::from_str(&format!("{{\"amount\":0,{fields}"))?;
                order.amount = f64::NAN;
                order
            }
        };
        sized.push(SizedOrder { order, size });
    }
    Ok((command, sized))
}

/// What a sized order goes out as, in the unit it was entered in.
#[derive(Clone, Debug, PartialEq)]
pub struct SentSize {
    /// The order's place in its command.
    pub index: usize,
    pub symbol: String,
    /// `base` or `quote`.
    pub unit: &'static str,
    /// Absent for the whole position.
    pub entered: Option<f64>,
    pub sent: f64,
}

/// Which orders of which commands named a size, and what they go out as, until the venue gets the
/// command: the engine may still refuse it or make it wait, and only an order that goes out has a
/// sent size.
#[derive(Default)]
pub(crate) struct UntoldSizes(Vec<Settled>);

pub(crate) struct Settled {
    pub(crate) command: CommandId,
    /// The places in the command of the orders that named a size.
    pub(crate) sized: Vec<usize>,
    pub(crate) told: Vec<SentSize>,
}

impl Settled {
    pub(crate) fn leave_out(&mut self, held: &Held) {
        self.told.retain(|size| !held.holds(size.index));
        self.sized = held.places_left(&self.sized);
    }
}

impl UntoldSizes {
    #[cfg(all(test, feature = "order-locks"))]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The orders that named a size of a `command` that has waited since.
    pub(crate) fn sized(&self, command: Option<CommandId>) -> &[usize] {
        let waiting = (self.0.iter()).find(|settled| Some(settled.command) == command);
        waiting.map_or(&[], |settled| &settled.sized)
    }

    pub(crate) fn keep(&mut self, settled: Settled) {
        // A repeated ID leaves the live command's alone.
        if !(self.0.iter()).any(|known| known.command == settled.command) {
            self.0.push(settled);
        }
    }

    /// Forgets the orders of `command` that `held` keeps back: they have no sent size.
    pub(crate) fn leave_out(&mut self, command: Option<CommandId>, held: &Held) {
        let waiting = (self.0.iter_mut()).find(|settled| Some(settled.command) == command);
        if let Some(settled) = waiting {
            settled.leave_out(held);
        }
    }

    #[inline(never)]
    pub(crate) fn take(&mut self, command: Option<CommandId>) -> Vec<SentSize> {
        let at = (self.0.iter()).position(|settled| Some(settled.command) == command);
        at.map_or_else(Vec::new, |at| self.0.swap_remove(at).told)
    }
}

/// What a venue says about its sizes.
pub struct Rules<'a> {
    pub minimum: &'a dyn Fn(&Market, OrderType) -> OrderMinimum,
    /// `rounds_down` also says whether the step is known to be in the order's own unit.
    pub sizes: SizeRules<'a>,
    /// The venue's `QuantityUnits`, as positions are held in the Store.
    pub quantity_units: u32,
}

impl Rules<'_> {
    /// The plain command a sized one becomes, with what each size goes out as; `None` for any
    /// other command. `by_symbol`: the venue's amend names the market.
    #[inline(never)]
    pub fn plain(
        &self,
        store: &Store,
        command: &Command,
        by_symbol: bool,
    ) -> Option<Result<(Command, Vec<SentSize>), VenueError>> {
        Some(match command {
            Command::PlaceSizedOrders { command, orders } => {
                self.resolve(store, orders.clone()).map(|(orders, told)| {
                    let command = *command;
                    (Command::PlaceOrders { command, orders }, told)
                })
            }
            Command::AmendOrderSize {
                command,
                id,
                symbol,
                size,
                price,
            } => self
                .resolve_amend(store, id, symbol, *size)
                .map(|(amount, told)| {
                    let (command, id, price, amount) = (*command, id.clone(), *price, Some(amount));
                    let plain = if by_symbol {
                        let symbol = symbol.clone();
                        Command::AmendOrderWithSymbol {
                            command,
                            id,
                            symbol,
                            price,
                            amount,
                        }
                    } else {
                        Command::AmendOrder {
                            command,
                            id,
                            price,
                            amount,
                        }
                    };
                    (plain, told.into_iter().collect())
                }),
            _ => return None,
        })
    }

    /// Gives every sized order its `amount`. One that cannot be read refuses the whole command.
    /// One too small to send keeps its exact amount: `placement_refusal` decides what its batch does.
    pub fn resolve(
        &self,
        store: &Store,
        orders: Vec<SizedOrder>,
    ) -> Result<(Vec<PlaceOrderOpts>, Vec<SentSize>), VenueError> {
        let rows = orders.len();
        let mut told = Vec::new();
        let mut resolved = Vec::with_capacity(rows);
        for (index, SizedOrder { mut order, size }) in orders.into_iter().enumerate() {
            if let Some(size) = size {
                let whole = protective(order.kind);
                let closes =
                    closing(&order, store.market(&order.symbol)).then(|| closed_side(order.side));
                let row = Row {
                    symbol: &order.symbol,
                    kind: order.kind,
                    close: order.close,
                    placed: true,
                    whole,
                    closes,
                    closing: Some(closes.is_some()),
                };
                let (amount, sent) = self.amount(store, row, size).map_err(|reason| {
                    crate::order_minimum::refused(if rows == 1 {
                        reason
                    } else {
                        format!(
                            "Order {} of {rows} ({}): {reason} None of the {rows} orders were sent.",
                            index + 1,
                            order.symbol
                        )
                    })
                })?;
                order.amount = amount;
                told.extend(sent.map(|sent| SentSize { index, ..sent }));
            }
            resolved.push(order);
        }
        Ok((resolved, told))
    }

    /// The new total, in the venue's units, of a resting order. The Store may not list the order
    /// yet; its size does not depend on that, but the whole position may be asked only of a stop.
    pub fn resolve_amend(
        &self,
        store: &Store,
        id: &str,
        symbol: &str,
        size: OrderSize,
    ) -> Result<(f64, Option<SentSize>), VenueError> {
        let stored = store.order(id);
        if stored.is_some_and(|order| order.symbol != symbol) {
            return Err(crate::order_minimum::refused(format!(
                "This order is not on {symbol}."
            )));
        }
        let kind = stored.map_or(OrderType::Limit, |order| order.kind);
        let row = Row {
            symbol,
            kind,
            close: stored.and_then(|order| order.close),
            placed: false,
            whole: protective(kind),
            closes: None,
            closing: stored.map(|order| resting_closing(order, store.market(symbol))),
        };
        self.amount(store, row, size)
            .map_err(crate::order_minimum::refused)
    }

    fn amount(
        &self,
        store: &Store,
        row: Row<'_>,
        size: OrderSize,
    ) -> Result<(f64, Option<SentSize>), String> {
        let venue = self.sizes.venue.unwrap_or("this exchange");
        if !self.sizes.rounds_down {
            return Err(format!(
                "Orders sized in coins or dollars aren't supported on {venue}."
            ));
        }
        let symbol = row.symbol;
        let market = store
            .market(symbol)
            .ok_or_else(|| format!("{symbol} is not listed on {venue}."))?;
        #[cfg(any(test, feature = "product-semantics"))]
        if store.is_option_market(symbol) {
            return Err(format!(
                "Options are sized in contracts, so {symbol} can't take a size in coins or dollars."
            ));
        }
        let inverse = market.is_inverse == Some(true);
        let (unit, currency) = if inverse {
            ("quote", market.quote.as_str())
        } else {
            ("base", market.base.as_str())
        };
        let tell = |entered, sent| {
            Some(SentSize {
                index: 0,
                symbol: symbol.to_owned(),
                unit,
                entered,
                sent,
            })
        };
        let entered = match (size, inverse) {
            (OrderSize::Base(value), false) | (OrderSize::Quote(value), true) => value,
            (OrderSize::Position, _) if row.whole => return Ok((0.0, None)),
            (OrderSize::Position, _) => {
                let Some(side) = row.closes else {
                    return Err("Only an order that closes a position can take its size.".into());
                };
                let amount = self.held(store, market, side)?;
                return Ok((amount, tell(None, worth(market, amount))));
            }
            _ => return Err(format!("{symbol} is sized in {currency}.")),
        };
        if !(entered.is_finite() && entered > 0.0) {
            return Err(format!(
                "Order size {entered} for {symbol} is not a valid size."
            ));
        }
        let minimum = (self.minimum)(market, row.kind);
        let exact = crate::order_minimum::per_contract(market, entered);
        let ignores_size = self.sizes.ignores_size(row.kind, row.close);
        // Rounding to an unknown step returns the size unrounded, and no minimum is judged either.
        if !ignores_size && !(minimum.step.is_finite() && minimum.step > 0.0) {
            return Err(format!("The order step of {symbol} is not known."));
        }
        let down = crate::num::floor_to_step(exact, minimum.step);
        let nearest = crate::num::adjust(exact, minimum.step);
        let spot = market.is_spot == Some(true);
        let closes = row.closing.unwrap_or(!spot);
        // Spot has no position a close could leave open, and may never ask for more than entered.
        let to_nearest = closes && !spot;
        let amount = match row.closing {
            _ if ignores_size => return Ok((exact, None)),
            // It may be a stop, which must not shrink, or an opening order, which must not grow.
            None if !spot && nearest != down => {
                return Err(format!(
                    "This order isn't loaded yet, so its size can only change in steps of {} {currency}.",
                    crate::num::format(worth(market, minimum.step))
                ));
            }
            _ if to_nearest => nearest,
            _ => down,
        };
        let sizes = SizeRules {
            in_coins: &[0],
            ..self.sizes
        };
        // A close is held to one step only.
        let least = OrderMinimum {
            amount: if closes { f64::NAN } else { minimum.amount },
            ..minimum
        };
        if let Some(reason) = refusal(market, least, exact, to_nearest, &sizes) {
            // Where the engine's check of placements refuses it too, that decides what the batch does.
            return if row.placed && refusal(market, minimum, exact, closes, &sizes).is_some() {
                Ok((exact, None))
            } else {
                Err(reason)
            };
        }
        if !(amount.is_finite() && amount > 0.0) {
            return Err(format!(
                "Order size {entered} for {symbol} is not a valid size."
            ));
        }
        Ok((amount, tell(Some(entered), worth(market, amount))))
    }

    /// The exact size of the position on `side`, in order-amount units.
    fn held(&self, store: &Store, market: &Market, side: PositionSide) -> Result<f64, String> {
        let mut open = store.positions().iter().filter(|position| {
            position.symbol == market.symbol && position.side == side && position.contracts != 0.0
        });
        let (Some(position), None) = (open.next(), open.next()) else {
            return Err(format!(
                "The size of the {} position to close is not known.",
                market.symbol
            ));
        };
        let [native, _] =
            crate::position_output::native_extras(position, Some(market), self.quantity_units);
        let amount = native.unwrap_or(position.contracts).abs();
        if amount.is_finite() && amount > 0.0 {
            Ok(amount)
        } else {
            Err(format!(
                "The size of the {} position to close is not known.",
                market.symbol
            ))
        }
    }
}

struct Row<'a> {
    symbol: &'a str,
    kind: OrderType,
    close: Option<bool>,
    /// A new order, which the engine's check of placements still sees.
    placed: bool,
    /// A size of 0 means the whole position to this order.
    whole: bool,
    /// The position side this order closes.
    closes: Option<PositionSide>,
    /// Whether the order can only reduce; `None` when the Store has not seen it.
    closing: Option<bool>,
}

fn closed_side(side: OrderSide) -> PositionSide {
    match side {
        OrderSide::Buy => PositionSide::Short,
        OrderSide::Sell => PositionSide::Long,
    }
}
