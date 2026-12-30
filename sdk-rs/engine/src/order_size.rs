//! An order sized in what the trader reads, instead of the venue's own `amount` (TEAL-1400).
//! `amount` keeps its meaning everywhere; a sized order leaves it out and carries `size`. The
//! engine turns `size` into the venue's units once, here, and says what was sent. An opening order
//! is rounded down, never larger than entered; one that only reduces goes to the nearest step, as
//! `sendableOrderSize` does, so a stop or close is never cut short.
use crate::Command;
use crate::error::VenueError;
use crate::model::{Market, OrderSide, OrderType, PlaceOrderOpts, PositionSide};
use crate::order_minimum::{OrderMinimum, closing, protective};
use crate::store::Store;
use serde::de::{self, IntoDeserializer, MapAccess, SeqAccess, Visitor, value};
use serde::{Deserialize, Deserializer};
use std::fmt;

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

impl<'de> Deserialize<'de> for SizedOrder {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Row;
        impl<'de> Visitor<'de> for Row {
            type Value = SizedOrder;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("struct PlaceOrderOpts")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<SizedOrder, A::Error> {
                let order = Deserialize::deserialize(value::SeqAccessDeserializer::new(seq))?;
                Ok(SizedOrder { order, size: None })
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<SizedOrder, A::Error> {
                let mut fields = Fields {
                    map,
                    size: None,
                    has_amount: false,
                    fills_amount: false,
                };
                let order =
                    Deserialize::deserialize(value::MapAccessDeserializer::new(&mut fields))?;
                Ok(SizedOrder {
                    order,
                    size: fields.size,
                })
            }
        }
        deserializer.deserialize_map(Row)
    }
}

/// An order's fields with `size` taken out and, in its place, an `amount` that is not a number.
struct Fields<A> {
    map: A,
    size: Option<OrderSize>,
    has_amount: bool,
    fills_amount: bool,
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for &mut Fields<A> {
    type Error = A::Error;

    fn next_key_seed<K: de::DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, A::Error> {
        while let Some(key) = self.map.next_key::<String>()? {
            if key != "size" {
                self.has_amount |= key == "amount";
                return seed.deserialize(key.into_deserializer()).map(Some);
            }
            if self.size.replace(self.map.next_value()?).is_some() {
                return Err(de::Error::duplicate_field("size"));
            }
        }
        if self.size.is_none() || self.fills_amount {
            return Ok(None);
        }
        if self.has_amount {
            return Err(de::Error::custom(
                "an order takes a size or an amount, not both",
            ));
        }
        self.fills_amount = true;
        seed.deserialize("amount".into_deserializer()).map(Some)
    }

    fn next_value_seed<T: de::DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<T::Value, A::Error> {
        if self.fills_amount {
            seed.deserialize(f64::NAN.into_deserializer())
        } else {
            self.map.next_value_seed(seed)
        }
    }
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

/// What a venue says about its sizes.
pub struct Rules<'a> {
    pub minimum: &'a dyn Fn(&Market, OrderType) -> OrderMinimum,
    /// `Venue::rounds_openings_down`: whether the step is known to be in the order's own unit.
    pub units_known: bool,
    /// `Venue::rounds_spot_closes_down`.
    pub spot_closes_down: bool,
    /// The venue's `QuantityUnits`, as positions are held in the Store.
    pub quantity_units: u32,
    pub venue: Option<&'a str>,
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

    /// Gives every sized order its `amount`. One that cannot be sent as entered refuses the
    /// whole command, so nothing is sent.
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
                let closes = closing(&order).then(|| closed_side(order.side));
                let row = Row {
                    symbol: &order.symbol,
                    kind: order.kind,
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
            whole: protective(kind),
            closes: None,
            closing: stored
                .map(|order| order.reduce_only || order.close == Some(true) || protective(kind)),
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
        let venue = self.venue.unwrap_or("this exchange");
        if !self.units_known {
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
        let down = crate::num::floor_to_step(exact, minimum.step);
        let nearest = crate::num::adjust(exact, minimum.step);
        let spot = market.is_spot == Some(true);
        let amount = match row.closing {
            Some(true) if !(spot && self.spot_closes_down) => nearest,
            // It may be a stop, which must not shrink, or an opening order, which must not grow.
            None if !spot && nearest != down => {
                return Err(format!(
                    "This order isn't loaded yet, so its size can only change in steps of {} {currency}.",
                    crate::num::format(worth(market, minimum.step))
                ));
            }
            _ => down,
        };
        let least = if row.closing == Some(false) && minimum.amount.is_finite() {
            minimum.step.max(minimum.amount)
        } else {
            minimum.step
        };
        if amount <= 0.0 || amount < least * (1.0 - crate::order_minimum::TOLERANCE) {
            return Err(format!(
                "Order size {} {currency} is below {venue}'s smallest order of {} {currency}.",
                crate::num::format(entered),
                crate::num::format(worth(market, least))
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

/// What `amount` is worth in the market's size currency.
fn worth(market: &Market, amount: f64) -> f64 {
    crate::num::significant15(amount * crate::order_minimum::contract_size(market))
}
