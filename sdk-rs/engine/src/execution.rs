//! Validated financial preparation, separate from native execution identity,
//! display observations and delivery. No progress is consumed by preparation.
use crate::num;

/// Arithmetic is a wire-compatibility policy, not market lot-size rounding.
#[derive(Clone, Copy, Debug)]
pub enum Arithmetic {
    Binary,
    DecimalRounded,
    DecimalCapped20,
}

impl Arithmetic {
    fn subtract(self, a: f64, b: f64) -> Result<f64, Rejection> {
        finite(match self {
            Self::Binary => a - b,
            Self::DecimalRounded => num::decimal_subtract(a, b),
            Self::DecimalCapped20 => num::decimal_subtract_capped20(a, b),
        })
    }
}

/// Quote values and quantities must describe the same cumulative interval.
#[derive(Clone, Copy, Debug)]
pub enum CumulativePrice {
    Direct(f64),
    Value {
        cumulative: Option<f64>,
        /// A fallback authorized by the native protocol, not an invented VWAP.
        fallback: Option<f64>,
    },
}

#[derive(Clone, Copy, Debug)]
pub enum Report {
    Cumulative {
        quantity: f64,
        price: CumulativePrice,
    },
    /// Last-quantity evidence can only use a direct execution price. A quote
    /// delta may span a different interval and cannot price this amount.
    Last {
        amount: f64,
        cumulative: Option<f64>,
        price: f64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejection {
    InvalidQuantity,
    InvalidValue,
    Unpriced,
    QuantityRegressed,
    ValueRegressed,
    NonFiniteArithmetic,
}

/// A trusted native bootstrap or accepted-delivery anchor. Its quantity does
/// not prove delivery of every preceding interval: native gap policies remain
/// explicit and must use an interval extension rather than reinterpret it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Cursor {
    quantity: f64,
    value: Option<f64>,
    /// While `value` is unknown, the last one trusted: a later total must exceed it.
    floor: f64,
    /// The total reported at this quantity contradicted `floor`. That is not the same
    /// as unknown: a repeat of it proves nothing, so only a larger quantity clears it.
    refused: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Prepared {
    amount: f64,
    price: f64,
    /// `price` is 0 because nothing prices this fill.
    unpriced: bool,
    next: Cursor,
}

/// A native observation may precede identity admission; inferred quote evidence
/// belongs only to the separately admitted delivery's `next` cursor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PreparedObservation {
    observation: Option<Cursor>,
    delivery: Option<Prepared>,
}

impl PreparedObservation {
    pub fn observation(self) -> Option<Cursor> {
        self.observation
    }

    pub fn delivery(self) -> Option<Prepared> {
        self.delivery
    }
}

impl Prepared {
    /// Scale only the public amount; cumulative anchors remain in native units.
    pub fn scaled(self, scale: f64, rounding: ExecutionRounding) -> Result<Self, Rejection> {
        let amount = scaled_quantity(self.amount, scale, rounding)?;
        let price = rounding.apply(self.price)?;
        if amount <= 0.0 {
            return Err(Rejection::InvalidQuantity);
        }
        if !self.unpriced {
            positive_price(price)?;
        }
        Ok(Self {
            amount,
            price,
            ..self
        })
    }

    /// Round only the public execution. Its cumulative anchor retains the
    /// native unrounded quantity and quote for the next report. An unpriced fill
    /// is refused here: a venue that announces one goes through `scaled`.
    pub fn rounded(self, rounding: ExecutionRounding) -> Result<Self, Rejection> {
        let amount = rounding.apply(self.amount)?;
        let price = rounding.apply(self.price)?;
        if amount <= 0.0 {
            return Err(Rejection::InvalidQuantity);
        }
        positive_price(price)?;
        Ok(Self {
            amount,
            price,
            ..self
        })
    }

    pub fn amount(self) -> f64 {
        self.amount
    }

    pub fn price(self) -> f64 {
        self.price
    }

    /// Install only after native identity/side/dedup admission and delivery.
    pub fn next(self) -> Cursor {
        self.next
    }
}

impl Cursor {
    /// Native observed-average policy: last quantity wins by presence. A missing
    /// direct price is the quote delta over the growth it covers, whatever part of
    /// it `last` names, or the order's average when the earlier quote is unknown.
    /// This is deliberately separate from the strict direct-price `Report::Last`.
    /// Whole-interval quote inference currently requires Binary arithmetic.
    /// Commit the observation before native dedup. After a unique Fill, only
    /// enrich a still-live same-endpoint cursor from `delivery.next()`.
    pub fn prepare_observed_average(
        self,
        quantity: f64,
        last: Option<f64>,
        average: Option<f64>,
        direct: Option<f64>,
        arithmetic: Arithmetic,
    ) -> Result<PreparedObservation, Rejection> {
        nonnegative(quantity, Rejection::InvalidQuantity)?;
        if let Some(last) = last {
            nonnegative(last, Rejection::InvalidQuantity)?;
        }
        if let Some(average) = average {
            nonnegative(average, Rejection::InvalidValue)?;
        }
        if let Some(direct) = direct {
            nonnegative(direct, Rejection::InvalidValue)?;
        }
        // Validate supplied product even for quiet/regressed/direct-priced
        // reports. An absent or zero average is not trusted historical quote.
        let value = finite(average.unwrap_or(0.0) * quantity)?;
        let growth = arithmetic.subtract(quantity, self.quantity)?.max(0.0);
        let amount = last.unwrap_or(growth);
        // A report at the same quantity can state the value an earlier one left out.
        let repairs = quantity == self.quantity
            && self.value.is_none()
            && value > 0.0
            && self.believes(quantity, value);
        let observation = (quantity > self.quantity || repairs)
            .then(|| Self::seed(quantity, average.filter(|n| *n > 0.0).map(|_| value)))
            .transpose()?;
        if amount == 0.0 {
            return Ok(PreparedObservation {
                observation,
                delivery: None,
            });
        }
        let price = match direct {
            Some(price) => price,
            None => match self.value.or((self.quantity == 0.0).then_some(0.0)) {
                Some(previous) if growth > 0.0 => {
                    let delta = arithmetic.subtract(value, previous)?;
                    derived_price(delta, previous + value, growth, self.quantity + quantity)?
                }
                Some(_) => return Err(Rejection::Unpriced),
                None => average.ok_or(Rejection::Unpriced)?,
            },
        };
        positive_price(price)?;
        let mut next = observation.unwrap_or(self);
        if observation.is_some()
            && next.value.is_none()
            && direct.is_some()
            && matches!(arithmetic, Arithmetic::Binary)
            && growth > 0.0
            && (amount - growth).abs() <= f64::EPSILON * (self.quantity + quantity)
        {
            // A priced last event proves the whole new interval only when it covers
            // growth: 0.3 - 0.2 is 0.1, but not in binary. Overflow/unavailable prefix
            // must not turn a valid direct execution into a rejected execution.
            if let Ok(inferred) = self.direct_suffix(quantity, price) {
                next = inferred;
            }
        }
        Ok(PreparedObservation {
            observation,
            delivery: Some(Prepared {
                amount,
                price,
                unpriced: false,
                next,
            }),
        })
    }

    /// Admit an observation without deciding whether it represents a live Fill.
    /// Missing historical quote and native lifecycle decisions remain explicit.
    pub fn prepare_prefix(
        previous: Option<Self>,
        quantity: f64,
        value: Option<f64>,
        arithmetic: Arithmetic,
    ) -> Result<Option<Self>, Rejection> {
        let next = Self::seed(quantity, value)?;
        if quantity > 0.0 && value == Some(0.0) {
            return Err(Rejection::InvalidValue);
        }
        if let Some(previous) = previous {
            if quantity <= previous.quantity {
                return Ok((quantity == previous.quantity
                    && previous.value.is_none()
                    && value.is_some_and(|value| previous.believes(quantity, value)))
                .then_some(next));
            }
            let Some(value) = value else {
                if previous.value.is_some() {
                    return Err(Rejection::Unpriced);
                }
                return Ok(Some(previous.unpriced_at(quantity, false)));
            };
            let trusted = previous.trusted();
            if trusted > 0.0 && arithmetic.subtract(value, trusted)? <= 0.0 {
                return Err(Rejection::ValueRegressed);
            }
        }
        Ok(Some(next))
    }

    /// Bind an average to its cumulative quantity. A report without one is priced
    /// by `fallback`, which leaves the quote unknown: it may be an order's limit
    /// price, and a quote built from it would misprice every later fill.
    pub fn prepare_average(
        self,
        quantity: f64,
        average: Option<f64>,
        fallback: Option<f64>,
        arithmetic: Arithmetic,
    ) -> Result<Option<Prepared>, Rejection> {
        nonnegative(quantity, Rejection::InvalidQuantity)?;
        if quantity <= self.quantity {
            return self.prepare(
                Report::Cumulative {
                    quantity,
                    price: CumulativePrice::Value {
                        cumulative: None,
                        fallback: None,
                    },
                },
                arithmetic,
            );
        }
        let price = match average {
            Some(average) => {
                nonnegative(average, Rejection::InvalidValue)?;
                CumulativePrice::Value {
                    cumulative: Some(finite(average * quantity)?),
                    // With no value for the earlier part, the order's own average is the
                    // only price known to cover the new part.
                    fallback: (self.quantity > 0.0 && self.value.is_none()).then_some(average),
                }
            }
            None => CumulativePrice::Direct(fallback.ok_or(Rejection::Unpriced)?),
        };
        self.prepare(Report::Cumulative { quantity, price }, arithmetic)
    }

    /// The last quote this order's reports agreed on.
    fn trusted(self) -> f64 {
        self.value.unwrap_or(self.floor)
    }

    /// Whether a total at `quantity` can be the order's: above the last trusted one,
    /// and not a repeat of a total already refused at this same quantity.
    fn believes(self, quantity: f64, value: f64) -> bool {
        let trusted = self.trusted();
        !(self.refused && quantity == self.quantity) && (trusted == 0.0 || value > trusted)
    }

    /// [`Self::prepare`], but a report that states no price, 0 or absent, prepares its fill
    /// without one. A corrupt price is still refused. An order's own price is never its fill's:
    /// it says at worst, not at what.
    pub fn prepare_unpriced(
        self,
        report: Report,
        arithmetic: Arithmetic,
    ) -> Result<Option<Prepared>, Rejection> {
        // Whether a total came with the report, which prices later fills if it can be the order's.
        let totalled = matches!(
            report,
            Report::Cumulative {
                price: CumulativePrice::Value { .. },
                ..
            }
        );
        // Any price takes the quantity through the same checks; this one reaches no cursor.
        let stand_in = match report {
            Report::Last {
                amount,
                cumulative,
                price: 0.0,
            } => Report::Last {
                amount,
                cumulative,
                price: 1.0,
            },
            Report::Cumulative {
                quantity,
                price: CumulativePrice::Direct(0.0),
            } => Report::Cumulative {
                quantity,
                price: CumulativePrice::Direct(1.0),
            },
            Report::Cumulative {
                quantity,
                price:
                    CumulativePrice::Value {
                        cumulative,
                        fallback: None,
                    },
            } if self.prepare(report, arithmetic) == Err(Rejection::Unpriced) => {
                Report::Cumulative {
                    quantity,
                    price: CumulativePrice::Value {
                        cumulative,
                        fallback: Some(1.0),
                    },
                }
            }
            priced => return self.prepare(priced, arithmetic),
        };
        Ok(self.prepare(stand_in, arithmetic)?.map(|prepared| {
            let next = prepared.next;
            Prepared {
                price: 0.0,
                unpriced: true,
                next: match next.value {
                    Some(value) if !totalled || self.believes(next.quantity, value) => next,
                    value => self.unpriced_at(next.quantity, value.is_some()),
                },
                ..prepared
            }
        }))
    }

    /// `prepared` from this cursor, on a report that also states the order's running average. That is
    /// the price of all its fills together, never of this one: a fill with no price of its own gets
    /// what the total grew by, and only where it is that whole growth. Otherwise its price stays unknown.
    /// The total then prices the next fill, unless it contradicts the last one trusted.
    pub fn with_average(
        self,
        prepared: Prepared,
        cumulative: Option<f64>,
        average: Option<f64>,
        arithmetic: Arithmetic,
    ) -> Prepared {
        let Some((quantity, average)) = cumulative
            .zip(average)
            .filter(|(quantity, average)| *quantity > self.quantity && *average > 0.0)
        else {
            return prepared;
        };
        let value = average * quantity;
        if !value.is_finite() || !self.believes(quantity, value) {
            let next = self.unpriced_at(quantity, true);
            return Prepared { next, ..prepared };
        }
        let own = || {
            let previous = self.value.or((self.quantity == 0.0).then_some(0.0))?;
            let growth = arithmetic.subtract(quantity, self.quantity).ok()?;
            let totals = self.quantity + quantity;
            if (prepared.amount - growth).abs() > f64::EPSILON * totals {
                return None;
            }
            let quote = arithmetic.subtract(value, previous).ok()?;
            let price = derived_price(quote, previous + value, growth, totals).ok()?;
            (price > 0.0).then_some(price)
        };
        let price = prepared.unpriced.then(own).flatten();
        Prepared {
            price: price.unwrap_or(prepared.price),
            unpriced: prepared.unpriced && price.is_none(),
            next: Self {
                quantity,
                value: Some(value),
                ..Self::default()
            },
            ..prepared
        }
    }

    /// Move to `quantity` without a value for it, keeping the last trusted one to
    /// judge later totals by. `refused` when a total was reported and not believed.
    pub fn unpriced_at(self, quantity: f64, refused: bool) -> Self {
        Self {
            quantity,
            value: None,
            floor: self.trusted(),
            refused,
        }
    }

    /// A fill no two totals can price, which still happened: at the order's average
    /// so far, or unpriced. An average whose total is not above the last trusted one,
    /// or is beyond any price above it, contradicts it, so it prices neither this fill
    /// nor, repeated, the next one.
    /// A missing average is no contradiction: the same quantity may still state it.
    pub fn announce(
        self,
        quantity: f64,
        average: Option<f64>,
        arithmetic: Arithmetic,
    ) -> Result<Prepared, Rejection> {
        nonnegative(quantity, Rejection::InvalidQuantity)?;
        let amount = arithmetic.subtract(quantity, self.quantity)?;
        if amount <= 0.0 {
            return Err(Rejection::InvalidQuantity);
        }
        let stated = average.filter(|price| *price > 0.0 && (*price * quantity).is_finite());
        let priced = stated.filter(|price| {
            // An increase too steep to be a price at all contradicts the earlier total too.
            let grown = price * quantity - self.trusted();
            self.believes(quantity, price * quantity) && (grown / amount).is_finite()
        });
        Ok(Prepared {
            amount,
            price: priced.unwrap_or(0.0),
            unpriced: priced.is_none(),
            next: match priced {
                Some(price) => Self::seed(quantity, Some(price * quantity))?,
                None => self.unpriced_at(quantity, stated.is_some()),
            },
        })
    }

    pub fn seed(quantity: f64, value: Option<f64>) -> Result<Self, Rejection> {
        nonnegative(quantity, Rejection::InvalidQuantity)?;
        if let Some(value) = value {
            nonnegative(value, Rejection::InvalidValue)?;
        }
        // Nothing fills for free: a zero quote of a filled quantity is a missing one.
        let value = value.filter(|value| *value > 0.0 || quantity == 0.0);
        Ok(Self {
            quantity,
            value,
            ..Self::default()
        })
    }

    /// Recover a historical prefix without emitting it. Missing quote stays
    /// missing unless the native protocol supplies a cumulative average.
    pub fn seed_with_average(
        quantity: f64,
        value: Option<f64>,
        average: Option<f64>,
    ) -> Result<Self, Rejection> {
        nonnegative(quantity, Rejection::InvalidQuantity)?;
        let value = match value {
            Some(value) => Some(value),
            None => match average {
                Some(average) => {
                    nonnegative(average, Rejection::InvalidValue)?;
                    if average == 0.0 {
                        None
                    } else {
                        Some(finite(average * quantity)?)
                    }
                }
                None => None,
            },
        };
        Self::seed(quantity, value)
    }

    pub fn quantity(self) -> f64 {
        self.quantity
    }

    pub fn value(self) -> Option<f64> {
        self.value
    }

    /// A validated correction may fill missing quote evidence at an already
    /// admitted endpoint, without moving quantity or replacing a known value.
    pub fn enrich_quote(self, observation: Self) -> Option<Self> {
        (self.quantity == observation.quantity
            && self.value.is_none()
            && observation
                .value
                .is_some_and(|value| self.believes(self.quantity, value)))
        .then_some(observation)
    }

    /// Extend a known quote anchor using a direct price for this exact suffix.
    pub fn direct_suffix(self, quantity: f64, price: f64) -> Result<Self, Rejection> {
        let interval = QuantityInterval::new(self.quantity, quantity)?;
        positive_price(price)?;
        let previous = self
            .value
            .or((self.quantity == 0.0).then_some(0.0))
            .ok_or(Rejection::Unpriced)?;
        let value = finite(previous + finite(interval.length() * price)?)?;
        Self::seed(quantity, Some(value))
    }

    /// Only for native recovery/bootstrap, never healthy display observations.
    pub fn merge_seed(self, seed: Self) -> Self {
        if seed.quantity > self.quantity {
            seed
        } else if seed.quantity == self.quantity {
            Self {
                value: seed.value.filter(|_| !self.refused).or(self.value),
                ..self
            }
        } else {
            self
        }
    }

    pub fn prepare(
        self,
        report: Report,
        arithmetic: Arithmetic,
    ) -> Result<Option<Prepared>, Rejection> {
        let (amount, price, next) = match report {
            Report::Last {
                amount,
                cumulative,
                price,
            } => {
                nonnegative(amount, Rejection::InvalidQuantity)?;
                if let Some(quantity) = cumulative {
                    nonnegative(quantity, Rejection::InvalidQuantity)?;
                }
                if amount == 0.0 {
                    return Ok(None);
                }
                positive_price(price)?;
                let quantity = match cumulative {
                    Some(quantity) => self.quantity.max(quantity),
                    None => finite(self.quantity + amount)?,
                };
                let value = (quantity == self.quantity).then_some(self.value).flatten();
                (amount, price, Self::seed(quantity, value)?)
            }
            Report::Cumulative { quantity, price } => {
                nonnegative(quantity, Rejection::InvalidQuantity)?;
                if quantity < self.quantity {
                    return Err(Rejection::QuantityRegressed);
                }
                if quantity == self.quantity {
                    return Ok(None);
                }
                let amount = arithmetic.subtract(quantity, self.quantity)?;
                if amount <= 0.0 {
                    return Err(Rejection::InvalidQuantity);
                }
                let (price, value) = match price {
                    CumulativePrice::Direct(price) => (price, None),
                    CumulativePrice::Value {
                        cumulative,
                        fallback,
                    } => {
                        if let Some(value) = cumulative {
                            // Preserve native recovery for a finite negative
                            // regression too; it is still rejected before effects.
                            if value.is_finite()
                                && self.value.is_some_and(|previous| value < previous)
                            {
                                return Err(Rejection::ValueRegressed);
                            }
                            nonnegative(value, Rejection::InvalidValue)?;
                        }
                        if let Some(price) = fallback {
                            positive_price(price)?;
                        }
                        let previous = self.value.or((self.quantity == 0.0).then_some(0.0));
                        let delta = cumulative
                            .zip(previous)
                            .map(|(value, previous)| arithmetic.subtract(value, previous))
                            .transpose()?;
                        let price = match (delta.filter(|delta| *delta > 0.0), cumulative, previous)
                        {
                            (Some(delta), Some(value), Some(previous)) => derived_price(
                                delta,
                                previous + value,
                                amount,
                                self.quantity + quantity,
                            )?,
                            _ => fallback.ok_or(Rejection::Unpriced)?,
                        };
                        (price, cumulative)
                    }
                };
                positive_price(price)?;
                (amount, price, Self::seed(quantity, value)?)
            }
        };
        Ok(Some(Prepared {
            amount,
            price,
            unpriced: false,
            next,
        }))
    }
}

/// Display/REST observations do not establish which executions were delivered.
#[derive(Clone, Copy, Debug)]
pub struct ObservedProgress {
    previous: f64,
    cumulative: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PreparedObserved {
    delivery: Prepared,
    observed: f64,
    position_amount: f64,
}

impl PreparedObserved {
    pub fn delivery(self) -> Prepared {
        self.delivery
    }

    pub fn observed(self) -> f64 {
        self.observed
    }

    pub fn position_amount(self) -> f64 {
        self.position_amount
    }
}

impl ObservedProgress {
    pub fn new(previous: f64, cumulative: Option<f64>) -> Result<Self, Rejection> {
        nonnegative(previous, Rejection::InvalidQuantity)?;
        if let Some(quantity) = cumulative {
            nonnegative(quantity, Rejection::InvalidQuantity)?;
        }
        Ok(Self {
            previous,
            cumulative,
        })
    }

    pub fn quantity(self) -> f64 {
        self.previous.max(self.cumulative.unwrap_or(self.previous))
    }

    pub fn delivery_start(self, delivered: f64) -> Result<f64, Rejection> {
        nonnegative(delivered, Rejection::InvalidQuantity)?;
        Ok(if self.cumulative.is_some_and(|n| n > self.previous) {
            self.previous.max(delivered)
        } else {
            delivered
        })
    }

    /// A native last quantity prices only the newly observed suffix. Unlike
    /// authoritative last evidence, it cannot replay quantity already observed.
    /// Accepted None still permits the caller's quiet identity bookkeeping.
    pub fn prepare_capped(
        self,
        last: Option<f64>,
        price: f64,
    ) -> Result<Option<PreparedObserved>, Rejection> {
        if let Some(amount) = last {
            nonnegative(amount, Rejection::InvalidQuantity)?;
        }
        let amount = match self.cumulative {
            Some(quantity) => {
                let growth = (quantity - self.previous).max(0.0);
                last.map_or(growth, |amount| amount.min(growth))
            }
            None => last.unwrap_or(0.0),
        };
        self.prepare(Cursor::seed(self.previous, None)?, Some(amount), price)
    }

    /// Native identity admission decides whether last quantity is authoritative.
    /// Missing last quantity uses only the proven observed/delivered suffix. A price of 0
    /// means the report states none: the fill is prepared without one.
    pub fn prepare(
        self,
        delivered: Cursor,
        last: Option<f64>,
        price: f64,
    ) -> Result<Option<PreparedObserved>, Rejection> {
        let amount = match last {
            Some(amount) => {
                nonnegative(amount, Rejection::InvalidQuantity)?;
                amount
            }
            None => match self.cumulative {
                Some(quantity) => (quantity - self.delivery_start(delivered.quantity)?).max(0.0),
                None => return Ok(None),
            },
        };
        let Some(delivery) = delivered.prepare_unpriced(
            Report::Last {
                amount,
                cumulative: self.cumulative,
                price,
            },
            Arithmetic::Binary,
        )?
        else {
            return Ok(None);
        };
        let observed = match self.cumulative {
            Some(_) => self.quantity(),
            None => finite(self.previous + amount)?,
        };
        let position_amount = self.cumulative.map_or(amount, |quantity| {
            amount.min((quantity - self.previous).max(0.0))
        });
        Ok(Some(PreparedObserved {
            delivery,
            observed,
            position_amount,
        }))
    }
}

/// Exact native financial output policy, independent of market lot sizes.
#[derive(Clone, Copy, Debug)]
pub enum ExecutionRounding {
    Binary,
    Significant15,
    ScaledSignificant15,
}

impl ExecutionRounding {
    /// `a - b` as this policy reports quantities; the caller's interval validates it.
    pub fn subtract(self, a: f64, b: f64) -> f64 {
        self.apply(a - b).unwrap_or(f64::NAN)
    }

    fn apply(self, value: f64) -> Result<f64, Rejection> {
        finite(value)?;
        finite(match self {
            Self::Binary => value,
            Self::Significant15 => num::significant15(value),
            Self::ScaledSignificant15 => num::significant15_scaled(value),
        })
    }
}

pub fn scaled_quantity(
    quantity: f64,
    scale: f64,
    rounding: ExecutionRounding,
) -> Result<f64, Rejection> {
    nonnegative(quantity, Rejection::InvalidQuantity)?;
    if !scale.is_finite() || scale <= 0.0 {
        return Err(Rejection::InvalidQuantity);
    }
    rounding.apply(finite(quantity * scale)?)
}

#[derive(Clone, Copy, Debug)]
pub struct QuantityInterval {
    start: f64,
    end: f64,
}

impl QuantityInterval {
    pub fn new(start: f64, end: f64) -> Result<Self, Rejection> {
        nonnegative(start, Rejection::InvalidQuantity)?;
        nonnegative(end, Rejection::InvalidQuantity)?;
        if end <= start {
            return Err(Rejection::InvalidQuantity);
        }
        finite(end - start)?;
        Ok(Self { start, end })
    }

    pub fn suffix(end: f64, last: f64, rounding: ExecutionRounding) -> Result<Self, Rejection> {
        nonnegative(end, Rejection::InvalidQuantity)?;
        if !last.is_finite() || last <= 0.0 || last > end {
            return Err(Rejection::InvalidQuantity);
        }
        Self::new(rounding.apply(end - last)?, end)
    }

    pub fn length(self) -> f64 {
        self.end - self.start
    }
}

/// Uniform prices may price clipped quantities; endpoint VWAP may only price
/// its complete interval. Both variants contain validated positive prices.
#[derive(Clone, Copy, Debug)]
pub struct PricedInterval {
    interval: QuantityInterval,
    price: f64,
    uniform: bool,
    rounding: ExecutionRounding,
}

impl PricedInterval {
    pub fn uniform(
        interval: QuantityInterval,
        price: f64,
        rounding: ExecutionRounding,
    ) -> Result<Self, Rejection> {
        positive_price(price)?;
        let price = rounding.apply(price)?;
        positive_price(price)?;
        Ok(Self {
            interval,
            price,
            uniform: true,
            rounding,
        })
    }

    /// An interval that filled with no proof of its price: the order's average so
    /// far, or unpriced (0). Parts of it already delivered stay delivered once.
    pub fn announced(
        interval: QuantityInterval,
        average: Option<f64>,
        rounding: ExecutionRounding,
    ) -> Self {
        let price = average
            .and_then(|price| rounding.apply(price).ok())
            .filter(|price| *price > 0.0)
            .unwrap_or(0.0);
        Self {
            interval,
            price,
            uniform: true,
            rounding,
        }
    }

    pub fn quotes(
        from: Cursor,
        to: Cursor,
        rounding: ExecutionRounding,
    ) -> Result<Self, Rejection> {
        let interval = QuantityInterval::new(from.quantity, to.quantity)?;
        let previous = from
            .value
            .or((from.quantity == 0.0).then_some(0.0))
            .ok_or(Rejection::Unpriced)?;
        let value = to.value.ok_or(Rejection::Unpriced)?;
        if value < previous {
            return Err(Rejection::ValueRegressed);
        }
        let price = rounding.apply(derived_price(
            finite(value - previous)?,
            previous + value,
            interval.length(),
            from.quantity + to.quantity,
        )?)?;
        positive_price(price)?;
        Ok(Self {
            interval,
            price,
            uniform: false,
            rounding,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IntervalDelivery {
    price: f64,
    amount: f64,
}

impl IntervalDelivery {
    pub fn price(self) -> f64 {
        self.price
    }

    pub fn amount(self) -> f64 {
        self.amount
    }
}

/// Bounded delivered-interval union. The floor suppresses retired/bootstrap
/// quantities; it does not claim that every preceding execution was delivered.
#[derive(Debug)]
pub struct IntervalHistory {
    floor: f64,
    limit: usize,
    intervals: Vec<(f64, f64)>,
}

/// Exclusive state access lasts until commit or drop, so a proposal cannot
/// become stale or be reused. Preparation performs no mutation/allocation.
#[derive(Debug)]
pub struct PreparedInterval<'a> {
    history: &'a mut IntervalHistory,
    interval: Option<QuantityInterval>,
    delivery: Option<IntervalDelivery>,
}

impl IntervalHistory {
    pub fn new(floor: f64, limit: usize) -> Result<Self, Rejection> {
        nonnegative(floor, Rejection::InvalidQuantity)?;
        if limit == 0 {
            return Err(Rejection::InvalidQuantity);
        }
        Ok(Self {
            floor,
            limit,
            intervals: Vec::new(),
        })
    }

    /// The suppressed start turned out to end earlier: what lies above `floor` may be
    /// delivered after all. Not once older intervals were retired into the floor.
    pub fn reopen(&mut self, floor: f64) {
        if self.intervals.len() < self.limit {
            self.floor = self.floor.min(floor);
        }
    }

    /// How much of `(from, to]` is above the floor and was never delivered.
    pub fn undelivered(&self, from: f64, to: f64) -> f64 {
        let start = from.max(self.floor);
        (to - start - self.between(start, to)).max(0.0)
    }

    /// How much up to `to` was delivered, apart from what the floor suppresses.
    pub fn delivered(&self, to: f64) -> f64 {
        self.between(self.floor, to)
    }

    fn between(&self, from: f64, to: f64) -> f64 {
        let part = |&(a, b): &(f64, f64)| (b.min(to) - a.max(from)).max(0.0);
        self.intervals.iter().map(part).sum()
    }

    pub fn prepare(&mut self, proof: PricedInterval) -> Result<PreparedInterval<'_>, Rejection> {
        let start = proof.interval.start.max(self.floor);
        let end = proof.interval.end;
        let (interval, delivery) = if end <= start {
            (None, None)
        } else {
            let mut amount = end - start;
            for &(from, to) in &self.intervals {
                amount = finite(amount - (end.min(to) - start.max(from)).max(0.0))?;
            }
            amount = amount.max(0.0);
            // Quantity coverage alone cannot price an arbitrary VWAP subset.
            if !proof.uniform
                && amount > 0.0
                && (start != proof.interval.start || amount != proof.interval.length())
            {
                return Err(Rejection::Unpriced);
            }
            let amount = proof.rounding.apply(amount)?;
            let delivery = (amount > 0.0).then_some(IntervalDelivery {
                price: proof.price,
                amount,
            });
            (Some(QuantityInterval { start, end }), delivery)
        };
        Ok(PreparedInterval {
            history: self,
            interval,
            delivery,
        })
    }
}

impl PreparedInterval<'_> {
    /// Native admission has completed. Commit before emitting the returned Fill.
    pub fn commit(self) -> Option<IntervalDelivery> {
        if let Some(interval) = self.interval {
            let intervals = &mut self.history.intervals;
            intervals.push((interval.start, interval.end));
            intervals.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut merged = 0;
            for index in 0..intervals.len() {
                let interval = intervals[index];
                if merged > 0 && interval.0 <= intervals[merged - 1].1 {
                    intervals[merged - 1].1 = intervals[merged - 1].1.max(interval.1);
                } else {
                    intervals[merged] = interval;
                    merged += 1;
                }
            }
            intervals.truncate(merged);
            if intervals.len() > self.history.limit {
                self.history.floor = intervals.remove(0).1;
            }
        }
        self.delivery
    }
}

/// The price of an interval known only by its quote and quantity, without the
/// binary noise of getting there (60321.6999999996). Each total carries up to
/// three half-ulp errors, and subtracting two large totals keeps all of it, so
/// the digits worth keeping depend on the totals, not on a fixed count. A real
/// average moves by at most ten times what the arithmetic already lost.
/// `quote_totals` and `quantity_totals` are both endpoints added up. Never pass
/// a price the venue reported.
pub fn derived_price(
    quote: f64,
    quote_totals: f64,
    quantity: f64,
    quantity_totals: f64,
) -> Result<f64, Rejection> {
    let price = finite(quote / quantity)?;
    let relative = 1.5 * f64::EPSILON * (quote_totals / quote + quantity_totals / quantity + 1.0);
    let decimals = -(2.0 * price * relative).log10();
    if price <= 0.0 || !decimals.is_finite() {
        return Ok(price);
    }
    // The cast saturates, so an error above one whole unit keeps whole units.
    let clean = format!("{price:.*}", decimals.floor() as usize)
        .parse()
        .unwrap_or(price);
    Ok(if clean > 0.0 { clean } else { price })
}

fn finite(value: f64) -> Result<f64, Rejection> {
    if value.is_finite() {
        Ok(value)
    } else {
        Err(Rejection::NonFiniteArithmetic)
    }
}

fn nonnegative(value: f64, error: Rejection) -> Result<(), Rejection> {
    if value.is_finite() && value >= 0.0 {
        Ok(())
    } else {
        Err(error)
    }
}

fn positive_price(price: f64) -> Result<(), Rejection> {
    if price.is_finite() && price > 0.0 {
        Ok(())
    } else {
        Err(Rejection::Unpriced)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_without_a_price_prepares_its_fill_without_one_and_a_corrupt_one_nothing() {
        let known = Cursor::seed(4.0, Some(400.0)).unwrap();
        let last = |price| Report::Last {
            amount: 2.0,
            cumulative: Some(6.0),
            price,
        };
        let total = |price| Report::Cumulative {
            quantity: 6.0,
            price,
        };
        let direct = |price| total(CumulativePrice::Direct(price));
        let value = |cumulative, fallback| {
            total(CumulativePrice::Value {
                cumulative,
                fallback,
            })
        };
        let arithmetic = Arithmetic::Binary;
        for report in [last(0.0), direct(0.0), value(None, None)] {
            assert_eq!(known.prepare(report, arithmetic), Err(Rejection::Unpriced));
            let fill = known.prepare_unpriced(report, arithmetic).unwrap().unwrap();
            assert_eq!((fill.price(), fill.amount()), (0.0, 2.0));
            assert_eq!(fill.next(), known.unpriced_at(6.0, false));
        }
        // A total prices the next fill, though not this one.
        let unknown = Cursor::seed(4.0, None).unwrap();
        let fill = unknown.prepare_unpriced(value(Some(600.0), None), arithmetic);
        let fill = fill.unwrap().unwrap();
        assert_eq!((fill.price(), fill.next().value()), (0.0, Some(600.0)));
        for other in [
            last(-1.0),
            last(f64::NAN),
            direct(-1.0),
            value(None, Some(-1.0)),
            last(99.0),
            direct(99.0),
            value(Some(620.0), None),
        ] {
            assert_eq!(
                known.prepare_unpriced(other, arithmetic),
                known.prepare(other, arithmetic)
            );
        }
    }

    #[test]
    fn a_total_that_cannot_be_the_orders_prices_no_later_fill() {
        let trusted = Cursor::seed(4.0, Some(400.0)).unwrap();
        let unknown = trusted.unpriced_at(5.0, false);
        let at = |quantity, cumulative| Report::Cumulative {
            quantity,
            price: CumulativePrice::Value {
                cumulative: Some(cumulative),
                fallback: None,
            },
        };
        let next = |cursor: Cursor, report| {
            let fill = cursor.prepare_unpriced(report, Arithmetic::Binary);
            fill.unwrap().unwrap()
        };
        for (cursor, total) in [(unknown, 390.0), (unknown, 400.0), (trusted, 400.0)] {
            let fill = next(cursor, at(6.0, total));
            assert_eq!((fill.price(), fill.next().value()), (0.0, None), "{total}");
            // Nor is it believed when it is repeated.
            let repeated = Cursor::seed(6.0, Some(total)).unwrap();
            assert_eq!(fill.next().enrich_quote(repeated), None);
            // The next total can be the order's: it prices no fill of its own, and those after it.
            let second = next(fill.next(), at(7.0, 720.0));
            assert_eq!((second.price(), second.next().value()), (0.0, Some(720.0)));
            let third = next(second.next(), at(8.0, 830.0));
            assert_eq!(third.price(), 110.0);
        }
    }

    #[test]
    fn undelivered_counts_the_holes_above_the_floor_and_the_start() {
        let mut history = IntervalHistory::new(2.0, 10).unwrap();
        assert_eq!(history.undelivered(0.0, 10.0), 8.0);
        for (from, to) in [(3.0, 5.0), (8.0, 9.0)] {
            let interval = QuantityInterval::new(from, to).unwrap();
            let proof = PricedInterval::uniform(interval, 100.0, ExecutionRounding::Binary);
            history.prepare(proof.unwrap()).unwrap().commit();
        }
        assert_eq!(history.undelivered(0.0, 10.0), 5.0);
        assert_eq!(history.undelivered(4.0, 10.0), 4.0);
        assert_eq!(history.undelivered(3.0, 5.0), 0.0);
        assert_eq!(history.undelivered(9.0, 1.0), 0.0);
        assert_eq!(history.delivered(4.0), 1.0);
        // The start was old only up to 1, so one more is open.
        history.reopen(1.0);
        assert_eq!(history.undelivered(0.0, 10.0), 6.0);
    }

    #[test]
    fn a_running_average_prices_a_fill_only_by_what_the_total_grew_by() {
        let arithmetic = Arithmetic::Binary;
        let known = Cursor::seed(4.0, Some(400.0)).unwrap();
        let unknown = Cursor::seed(4.0, None).unwrap();
        // The cursor, the fill's amount and own price, the average at 6; its price and the value kept.
        for (cursor, amount, own, average, price, value) in [
            (Cursor::default(), 6.0, 0.0, Some(101.0), 101.0, Some(606.0)),
            (known, 2.0, 0.0, Some(101.0), 103.0, Some(606.0)),
            (known, 2.0, 99.0, Some(101.0), 99.0, Some(606.0)),
            // Another fill is in the growth, or the earlier value is not known.
            (known, 1.0, 0.0, Some(101.0), 0.0, Some(606.0)),
            (unknown, 2.0, 0.0, Some(101.0), 0.0, Some(606.0)),
            // A total below the last one, or none.
            (known, 2.0, 0.0, Some(60.0), 0.0, None),
            (known, 2.0, 99.0, Some(60.0), 99.0, None),
            (known, 2.0, 0.0, None, 0.0, None),
            (known, 2.0, 0.0, Some(0.0), 0.0, None),
        ] {
            let report = Report::Last {
                amount,
                cumulative: Some(6.0),
                price: own,
            };
            let fill = cursor
                .prepare_unpriced(report, arithmetic)
                .unwrap()
                .unwrap();
            let fill = cursor.with_average(fill, Some(6.0), average, arithmetic);
            let case = format!("{cursor:?} {amount} {own} {average:?}");
            assert_eq!((fill.price(), fill.amount()), (price, amount), "{case}");
            assert_eq!(fill.next().quantity(), 6.0, "{case}");
            assert_eq!(fill.next().value(), value, "{case}");
            assert_eq!(fill.unpriced, price == 0.0, "{case}");
        }
    }

    #[test]
    fn observed_average_separates_observation_from_unique_delivery_quote() {
        for average in [None, Some(0.0)] {
            let prepared = Cursor::default()
                .prepare_observed_average(1.0, Some(1.0), average, Some(100.0), Arithmetic::Binary)
                .unwrap();
            let observed = prepared.observation().unwrap();
            assert_eq!(observed, Cursor::seed(1.0, None).unwrap());
            let fill = prepared.delivery().unwrap();
            assert_eq!((fill.price(), fill.amount()), (100.0, 1.0));
            let unique = observed.enrich_quote(fill.next()).unwrap();
            assert_eq!(unique.value(), Some(100.0));
            let follow = unique
                .prepare_observed_average(2.0, None, Some(100.0), None, Arithmetic::Binary)
                .unwrap()
                .delivery()
                .unwrap();
            assert_eq!((follow.price(), follow.amount()), (100.0, 1.0));
            // A duplicate may install the observation but cannot install next.
            let duplicate_follow = observed
                .prepare_observed_average(2.0, None, Some(100.0), None, Arithmetic::Binary)
                .unwrap()
                .delivery()
                .unwrap();
            assert_eq!(duplicate_follow.price(), 100.0);
        }
    }

    #[test]
    fn observed_average_requires_whole_growth_and_known_prefix_for_inference() {
        for (cursor, quantity, last) in [
            (Cursor::default(), 10.0, 1.0),
            (Cursor::seed(1.0, None).unwrap(), 2.0, 1.0),
            (Cursor::seed(0.2, Some(20.0)).unwrap(), 0.3, 0.09),
        ] {
            let result = cursor
                .prepare_observed_average(
                    quantity,
                    Some(last),
                    None,
                    Some(100.0),
                    Arithmetic::Binary,
                )
                .unwrap();
            assert_eq!(result.observation().unwrap().value(), None);
            assert_eq!(result.delivery().unwrap().next().value(), None);
        }
        // 0.3 - 0.2 is the reported 0.1 apart from binary noise, so 20 + 0.1 * 100 is known.
        let covered = Cursor::seed(0.2, Some(20.0))
            .unwrap()
            .prepare_observed_average(0.3, Some(0.1), None, Some(100.0), Arithmetic::Binary)
            .unwrap()
            .delivery()
            .unwrap()
            .next();
        let after = covered
            .prepare_observed_average(0.4, None, Some(101.0), None, Arithmetic::Binary)
            .unwrap()
            .delivery()
            .unwrap();
        assert_eq!(after.price(), 104.0);
        let quiet = Cursor::default()
            .prepare_observed_average(1.0, Some(0.0), None, Some(100.0), Arithmetic::Binary)
            .unwrap();
        assert!(quiet.delivery().is_none());
        assert_eq!(quiet.observation().unwrap().value(), None);
    }

    #[test]
    fn observed_average_does_not_rewrite_existing_or_regressed_quote() {
        let previous = Cursor::seed(2.0, Some(200.0)).unwrap();
        for quantity in [0.0, 1.0, 2.0] {
            let result = previous
                .prepare_observed_average(
                    quantity,
                    Some(0.25),
                    Some(1.0),
                    Some(90.0),
                    Arithmetic::Binary,
                )
                .unwrap();
            assert!(result.observation().is_none());
            let fill = result.delivery().unwrap();
            assert_eq!(
                (fill.price(), fill.amount(), fill.next()),
                (90.0, 0.25, previous)
            );
        }
        let average = previous
            .prepare_observed_average(3.0, Some(1.0), Some(1.0), Some(90.0), Arithmetic::Binary)
            .unwrap();
        // Direct price wins even when an unused average quote regresses.
        assert_eq!(average.observation().unwrap().value(), Some(3.0));
        assert_eq!(average.delivery().unwrap().next().value(), Some(3.0));
        assert!(
            previous
                .enrich_quote(Cursor::seed(2.0, Some(999.0)).unwrap())
                .is_none()
        );
        assert!(
            Cursor::seed(2.0, None)
                .unwrap()
                .enrich_quote(Cursor::seed(3.0, Some(300.0)).unwrap())
                .is_none()
        );
    }

    #[test]
    fn observed_average_preserves_arbitrary_last_and_zero_presence_policies() {
        let previous = Cursor::seed(1.0, Some(100.0)).unwrap();
        let fill = previous
            .prepare_observed_average(2.0, Some(0.25), Some(110.0), None, Arithmetic::Binary)
            .unwrap()
            .delivery()
            .unwrap();
        // 220 - 100 covers one whole unit, of which this report names a quarter.
        assert_eq!((fill.amount(), fill.price()), (0.25, 120.0));
        let quiet = previous
            .prepare_observed_average(2.0, Some(0.0), Some(110.0), Some(0.0), Arithmetic::Binary)
            .unwrap();
        assert!(quiet.delivery().is_none());
        assert_eq!(quiet.observation().unwrap().value(), Some(220.0));
        assert!(
            previous
                .prepare_observed_average(
                    2.0,
                    Some(1.0),
                    Some(110.0),
                    Some(0.0),
                    Arithmetic::Binary
                )
                .is_err()
        );
    }

    #[test]
    fn observed_average_rejects_supplied_invalid_values_even_when_unused() {
        for quantity in [2.0, 3.0, 4.0] {
            for last in [0.0, 1.0] {
                assert!(
                    Cursor::seed(3.0, Some(300.0))
                        .unwrap()
                        .prepare_observed_average(
                            quantity,
                            Some(last),
                            Some(f64::MAX),
                            Some(100.0),
                            Arithmetic::Binary
                        )
                        .is_err()
                );
            }
        }
        for bad in [-1.0, f64::NAN, f64::INFINITY] {
            for (quantity, last, average, direct) in [
                (bad, Some(0.0), None, None),
                (1.0, Some(bad), None, Some(100.0)),
                (1.0, Some(0.0), Some(bad), Some(100.0)),
                (1.0, Some(0.0), None, Some(bad)),
            ] {
                assert!(
                    Cursor::default()
                        .prepare_observed_average(
                            quantity,
                            last,
                            average,
                            direct,
                            Arithmetic::Binary
                        )
                        .is_err()
                );
            }
        }
    }

    #[test]
    fn observed_average_inferred_overflow_is_best_effort_only() {
        let previous = Cursor::seed(1.0, Some(f64::MAX)).unwrap();
        let result = previous
            .prepare_observed_average(2.0, Some(1.0), None, Some(f64::MAX), Arithmetic::Binary)
            .unwrap();
        let fill = result.delivery().unwrap();
        assert_eq!(
            (fill.amount(), fill.price(), fill.next().value()),
            (1.0, f64::MAX, None)
        );
        assert!(
            previous
                .prepare_observed_average(
                    2.0,
                    Some(0.0),
                    Some(f64::MAX),
                    Some(100.0),
                    Arithmetic::Binary
                )
                .is_err()
        );
    }

    #[test]
    fn observed_average_nonbinary_delivery_does_not_infer_binary_quote() {
        for arithmetic in [Arithmetic::DecimalRounded, Arithmetic::DecimalCapped20] {
            let previous = Cursor::seed(0.2, Some(20.0)).unwrap();
            let result = previous
                .prepare_observed_average(0.3, None, None, Some(100.0), arithmetic)
                .unwrap();
            let fill = result.delivery().unwrap();
            assert_eq!(fill.amount(), arithmetic.subtract(0.3, 0.2).unwrap());
            assert_eq!(fill.price(), 100.0);
            assert_eq!(fill.next().value(), None);
        }
    }

    fn uniform(start: f64, end: f64, price: f64) -> PricedInterval {
        PricedInterval::uniform(
            QuantityInterval::new(start, end).unwrap(),
            price,
            ExecutionRounding::Significant15,
        )
        .unwrap()
    }

    fn interval_fill(history: &mut IntervalHistory, start: f64, end: f64) -> Option<(f64, f64)> {
        history
            .prepare(uniform(start, end, 100.0))
            .unwrap()
            .commit()
            .map(|delivery| (delivery.price(), delivery.amount()))
    }

    #[test]
    fn capped_last_preserves_full_observation_and_native_suffix() {
        for (last, amount) in [(Some(0.25), 0.25), (Some(4.0), 1.0), (None, 1.0)] {
            let prepared = ObservedProgress::new(2.0, Some(3.0))
                .unwrap()
                .prepare_capped(last, 100.0)
                .unwrap()
                .unwrap();
            assert_eq!(prepared.delivery().amount(), amount);
            assert_eq!(prepared.delivery().price(), 100.0);
            assert_eq!(prepared.observed(), 3.0);
            assert_eq!(prepared.delivery().next().quantity(), 3.0);
        }
        let gap = ObservedProgress::new(0.0, Some(10.0))
            .unwrap()
            .prepare_capped(Some(0.5), 100.0)
            .unwrap()
            .unwrap();
        assert_eq!(gap.delivery().amount(), 0.5);
        assert_eq!(gap.observed(), 10.0);
    }

    #[test]
    fn capped_last_quiet_observations_do_not_require_unused_price() {
        for (previous, cumulative, last) in [
            (2.0, Some(2.0), Some(0.5)),
            (2.0, Some(1.0), Some(0.5)),
            (2.0, Some(3.0), Some(0.0)),
            (2.0, None, None),
        ] {
            let progress = ObservedProgress::new(previous, cumulative).unwrap();
            assert_eq!(progress.prepare_capped(last, 0.0), Ok(None));
            assert_eq!(
                progress.quantity(),
                previous.max(cumulative.unwrap_or(previous))
            );
        }
        assert_eq!(
            ObservedProgress::new(2.0, Some(2.0))
                .unwrap()
                .prepare_capped(Some(-1.0), 100.0),
            Err(Rejection::InvalidQuantity)
        );
    }

    #[test]
    fn capped_last_validates_before_progress_and_checks_unanchored_addition() {
        let progress = ObservedProgress::new(0.25, Some(0.75)).unwrap();
        for price in [-1.0, f64::INFINITY, f64::NAN] {
            assert_eq!(
                progress.prepare_capped(Some(0.5), price),
                Err(Rejection::Unpriced)
            );
        }
        let unpriced = progress.prepare_capped(Some(0.5), 0.0).unwrap().unwrap();
        assert_eq!(unpriced.delivery().price(), 0.0);
        assert_eq!(
            (unpriced.delivery().amount(), unpriced.observed()),
            (0.5, 0.75)
        );
        let corrected = progress.prepare_capped(Some(0.5), 100.0).unwrap().unwrap();
        assert_eq!(corrected.delivery().amount(), 0.5);
        assert_eq!(corrected.observed(), 0.75);
        assert_eq!(
            ObservedProgress::new(f64::MAX, None)
                .unwrap()
                .prepare_capped(Some(f64::MAX), 100.0),
            Err(Rejection::NonFiniteArithmetic)
        );
        let unanchored = ObservedProgress::new(2.0, None)
            .unwrap()
            .prepare_capped(Some(0.5), 100.0)
            .unwrap()
            .unwrap();
        assert_eq!(unanchored.observed(), 2.5);
        assert_eq!(unanchored.delivery().amount(), 0.5);
    }

    #[test]
    fn prefix_observation_preserves_missing_only_enrichment_and_quiet_history() {
        let missing = Cursor::seed(1.0, None).unwrap();
        let known = Cursor::seed(1.0, Some(100.0)).unwrap();
        let policy = Arithmetic::DecimalCapped20;
        assert_eq!(
            Cursor::prepare_prefix(Some(missing), 1.0, Some(100.0), policy),
            Ok(Some(known))
        );
        assert_eq!(
            Cursor::prepare_prefix(Some(known), 1.0, Some(200.0), policy),
            Ok(None)
        );
        assert_eq!(
            Cursor::prepare_prefix(Some(known), 0.5, Some(50.0), policy),
            Ok(None)
        );
        assert_eq!(
            Cursor::prepare_prefix(Some(known), 2.0, None, policy),
            Err(Rejection::Unpriced)
        );
        assert_eq!(
            Cursor::prepare_prefix(Some(known), 2.0, Some(100.0), policy),
            Err(Rejection::ValueRegressed)
        );
        assert_eq!(
            Cursor::prepare_prefix(Some(known), 1.0, Some(f64::INFINITY), policy),
            Err(Rejection::InvalidValue)
        );
        assert_eq!(
            Cursor::prepare_prefix(None, 1.0, Some(0.0), policy),
            Err(Rejection::InvalidValue)
        );
        assert_eq!(
            Cursor::prepare_prefix(None, 0.0, Some(0.0), policy),
            Ok(Some(Cursor::seed(0.0, Some(0.0)).unwrap()))
        );
        assert_eq!(
            Cursor::prepare_prefix(Some(missing), 2.0, Some(200.0), policy),
            Ok(Some(Cursor::seed(2.0, Some(200.0)).unwrap()))
        );
    }

    #[test]
    fn finite_prefix_observation_does_not_authorize_an_overflowing_public_price() {
        let previous = Cursor::seed(1.0, Some(1.0)).unwrap();
        let next = Cursor::prepare_prefix(
            Some(previous),
            1.5,
            Some(1.5e308),
            Arithmetic::DecimalCapped20,
        )
        .unwrap()
        .unwrap();
        assert_eq!(next.quantity(), 1.5);
        assert_eq!(next.value(), Some(1.5e308));
        assert_eq!(
            previous.prepare(
                Report::Cumulative {
                    quantity: 1.5,
                    price: CumulativePrice::Value {
                        cumulative: Some(1.5e308),
                        fallback: None
                    },
                },
                Arithmetic::DecimalCapped20
            ),
            Err(Rejection::NonFiniteArithmetic)
        );
        let corrected = previous
            .prepare(
                Report::Cumulative {
                    quantity: 1.5,
                    price: CumulativePrice::Value {
                        cumulative: Some(150.0),
                        fallback: None,
                    },
                },
                Arithmetic::DecimalCapped20,
            )
            .unwrap()
            .unwrap()
            .scaled(0.001, ExecutionRounding::ScaledSignificant15)
            .unwrap();
        assert_eq!((corrected.price(), corrected.amount()), (298.0, 0.0005));
        assert_eq!(corrected.next(), Cursor::seed(1.5, Some(150.0)).unwrap());
    }

    #[test]
    fn capped_decimal_and_scaled_output_keep_native_anchors_and_reject_bad_outputs() {
        let next_quantity = 0.30000000000000004;
        let prepared = Cursor::default()
            .prepare(
                Report::Cumulative {
                    quantity: next_quantity,
                    price: CumulativePrice::Value {
                        cumulative: Some(36.0),
                        fallback: None,
                    },
                },
                Arithmetic::DecimalCapped20,
            )
            .unwrap()
            .unwrap();
        let scaled = prepared
            .scaled(0.001, ExecutionRounding::ScaledSignificant15)
            .unwrap();
        assert_eq!((scaled.price(), scaled.amount()), (120.0, 0.0003));
        assert_eq!(scaled.next(), prepared.next());
        assert_eq!(scaled.next().quantity(), next_quantity);
        for scale in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(
                prepared
                    .scaled(scale, ExecutionRounding::ScaledSignificant15)
                    .is_err()
            );
        }
        let large = Cursor::default()
            .prepare(
                Report::Last {
                    amount: 2.0,
                    cumulative: None,
                    price: 100.0,
                },
                Arithmetic::Binary,
            )
            .unwrap()
            .unwrap();
        assert!(
            large
                .scaled(f64::MAX, ExecutionRounding::ScaledSignificant15)
                .is_err()
        );
        let tiny_price = Cursor::default()
            .prepare(
                Report::Last {
                    amount: 1.0,
                    cumulative: None,
                    price: 1e-310,
                },
                Arithmetic::Binary,
            )
            .unwrap()
            .unwrap();
        assert!(
            tiny_price
                .scaled(1.0, ExecutionRounding::ScaledSignificant15)
                .is_err()
        );
        let tiny_prefix = Cursor::seed(1e-21, Some(1.0)).unwrap();
        assert_eq!(
            tiny_prefix.prepare(
                Report::Cumulative {
                    quantity: 2e-21,
                    price: CumulativePrice::Value {
                        cumulative: Some(2.0),
                        fallback: None
                    },
                },
                Arithmetic::DecimalCapped20
            ),
            Err(Rejection::InvalidQuantity)
        );
    }

    /// `lots` already filled at `average`, then `last` lots at `price`, reported as a running average.
    fn suffix_price(lots: f64, average: f64, last: f64, price: f64) -> f64 {
        let total = lots + last;
        let running = (lots * average + last * price) / total;
        Cursor::seed(lots, Some(average * lots))
            .unwrap()
            .prepare_average(total, Some(running), None, Arithmetic::Binary)
            .unwrap()
            .unwrap()
            .price()
    }

    #[test]
    fn a_price_derived_from_running_averages_is_clean_whatever_was_filled_before() {
        for (average, price) in [
            (60321.413256789, 60321.7),
            (0.0000123399871, 0.00001234),
            (1.23456789, 1.2345),
            (98765.4321, 98765.0),
        ] {
            for lots in [1, 20, 57, 111, 400, 9_999, 1_000_000] {
                for last in 1..=4 {
                    assert_eq!(
                        suffix_price(lots as f64, average, last as f64, price),
                        price,
                        "{lots} lots at {average}, then {last}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_real_average_keeps_its_place_between_two_price_steps() {
        // One third of the way between 60321.7 and 60321.8.
        let real = 60321.7 + 0.1 / 3.0;
        for lots in [1.0, 57.0, 400.0] {
            let price = suffix_price(lots, 60321.413256789, 3.0, real);
            assert!((price - real).abs() < 1e-7, "{price}");
        }
        // Close to a step, but not on it.
        assert_eq!(
            suffix_price(57.0, 60321.413256789, 3.0, 60321.700001),
            60321.700001
        );
    }

    #[test]
    fn an_unknown_earlier_quote_never_prices_a_fill_with_the_whole_order() {
        // 11 filled at an average of 100; how the first 10 were priced is unknown.
        for last in [None, Some(1.0), Some(0.25)] {
            let unknown = Cursor::seed(10.0, None).unwrap();
            let fill = unknown
                .prepare_observed_average(11.0, last, Some(100.0), None, Arithmetic::Binary)
                .unwrap()
                .delivery()
                .unwrap();
            assert_eq!((fill.price(), fill.amount()), (100.0, last.unwrap_or(1.0)));
            // The next report has both ends again: (12 * 101 - 1100) / 1.
            let next = fill
                .next()
                .prepare_observed_average(12.0, None, Some(101.0), None, Arithmetic::Binary)
                .unwrap()
                .delivery()
                .unwrap();
            assert_eq!(next.price(), 112.0);
        }
        // The value can also arrive in a report that fills nothing: (11 * 101 - 10 * 100) / 1.
        let repaired = Cursor::seed(10.0, None)
            .unwrap()
            .prepare_observed_average(10.0, None, Some(100.0), None, Arithmetic::Binary)
            .unwrap();
        assert!(repaired.delivery().is_none());
        let exact = repaired
            .observation()
            .unwrap()
            .prepare_observed_average(11.0, None, Some(101.0), None, Arithmetic::Binary)
            .unwrap()
            .delivery()
            .unwrap();
        assert_eq!(exact.price(), 111.0);
        // The first report after a restart names only the last part of what it totals.
        let restarted = Cursor::default()
            .prepare_observed_average(11.0, Some(1.0), Some(100.0), None, Arithmetic::Binary)
            .unwrap()
            .delivery()
            .unwrap();
        assert_eq!((restarted.price(), restarted.amount()), (100.0, 1.0));
        // No average either: no price.
        assert_eq!(
            Cursor::seed(10.0, None).unwrap().prepare_observed_average(
                11.0,
                None,
                None,
                None,
                Arithmetic::Binary
            ),
            Err(Rejection::Unpriced)
        );
    }

    #[test]
    fn a_fill_without_a_provable_price_is_still_announced_once() {
        let rounding = ExecutionRounding::ScaledSignificant15;
        let announce = |from: Cursor, average| {
            let fill = from
                .announce(6.0, average, Arithmetic::DecimalCapped20)
                .unwrap()
                .scaled(0.001, rounding)
                .unwrap();
            (fill.price(), fill.amount(), fill.next())
        };
        let unknown = Cursor::seed(4.0, None).unwrap();
        let known = Cursor::seed(4.0, Some(400.0)).unwrap();
        let next = Cursor::seed(6.0, Some(720.0)).unwrap();
        assert_eq!(announce(unknown, Some(120.0)), (120.0, 0.002, next));
        // 6 at 50 is less than the first 4 cost, so 50 is no price either.
        assert_eq!(
            announce(known, Some(50.0)),
            (0.0, 0.002, known.unpriced_at(6.0, true))
        );
        // So is a finite total whose increase over half a unit is not a finite price.
        let steep = known
            .announce(4.5, Some(3e307), Arithmetic::Binary)
            .unwrap();
        assert_eq!(steep.price(), 0.0);
        assert_eq!(steep.next(), known.unpriced_at(4.5, true));
        for missing in [None, Some(0.0), Some(f64::NAN), Some(f64::MAX)] {
            assert_eq!(
                announce(known, missing),
                (0.0, 0.002, known.unpriced_at(6.0, false))
            );
        }
        for quantity in [4.0, 3.0] {
            assert_eq!(
                known.announce(quantity, Some(100.0), Arithmetic::Binary),
                Err(Rejection::InvalidQuantity)
            );
        }

        let mut history = IntervalHistory::new(0.0, 500).unwrap();
        let whole = QuantityInterval::new(0.0, 3.0).unwrap();
        interval_fill(&mut history, 0.0, 1.0);
        for (average, delivered) in [(None, Some((0.0, 2.0))), (Some(100.0), None)] {
            let fill = history
                .prepare(PricedInterval::announced(whole, average, rounding))
                .unwrap()
                .commit();
            assert_eq!(fill.map(|fill| (fill.price(), fill.amount())), delivered);
        }
    }

    #[test]
    fn a_refused_total_stays_refused_until_a_larger_quantity_fits_again() {
        let policy = Arithmetic::DecimalCapped20;
        let known = Cursor::seed(4.0, Some(400.0)).unwrap();
        let refused = known.announce(6.0, Some(50.0), policy).unwrap().next();
        // The same quantity again, whatever it states and however it arrives.
        for total in [300.0, 401.0, 720.0] {
            let repeat = Cursor::seed(6.0, Some(total)).unwrap();
            assert_eq!(refused.enrich_quote(repeat), None);
            assert_eq!(refused.merge_seed(repeat), refused);
            assert_eq!(
                Cursor::prepare_prefix(Some(refused), 6.0, Some(total), policy),
                Ok(None)
            );
            let observed = refused
                .prepare_observed_average(6.0, None, Some(total / 6.0), None, Arithmetic::Binary)
                .unwrap();
            assert_eq!(observed.observation(), None);
        }
        // More filled, but still not above the 400 the first four cost.
        let still = refused.announce(7.0, Some(50.0), policy).unwrap();
        assert_eq!((still.price(), still.next().value()), (0.0, None));
        assert_eq!(
            Cursor::prepare_prefix(Some(refused), 7.0, Some(350.0), policy),
            Err(Rejection::ValueRegressed)
        );
        // Consistent again: the average prices this one, and the next is exact.
        let fits = still.next().announce(8.0, Some(130.0), policy).unwrap();
        assert_eq!((fits.price(), fits.next().value()), (130.0, Some(1040.0)));

        // An average that was only missing can still come, if it fits.
        let missing = known.announce(6.0, None, policy).unwrap().next();
        let at = |total| Cursor::seed(6.0, Some(total)).unwrap();
        assert_eq!(missing.enrich_quote(at(300.0)), None);
        assert_eq!(missing.enrich_quote(at(720.0)), Some(at(720.0)));
    }

    #[test]
    fn only_an_announced_fill_may_be_scaled_without_a_price() {
        let rounding = ExecutionRounding::ScaledSignificant15;
        let announced = Cursor::default()
            .announce(1.0, None, Arithmetic::Binary)
            .unwrap();
        assert_eq!(announced.scaled(1.0, rounding).unwrap().price(), 0.0);
        assert!(announced.rounded(rounding).is_err());
        for price in [0.0, -0.0] {
            let priced = Prepared {
                price,
                unpriced: false,
                ..announced
            };
            assert_eq!(priced.scaled(1.0, rounding), Err(Rejection::Unpriced));
        }
    }

    #[test]
    fn a_reported_price_is_never_rounded() {
        let reported = 60321.700000000004;
        let seed = Cursor::seed(400.0, Some(400.0 * 60321.413256789)).unwrap();
        let suffix = seed
            .prepare_average(401.0, None, Some(reported), Arithmetic::Binary)
            .unwrap()
            .unwrap();
        assert_eq!(suffix.price(), reported);
        for price in [
            CumulativePrice::Direct(reported),
            CumulativePrice::Value {
                cumulative: None,
                fallback: Some(reported),
            },
        ] {
            let report = Report::Cumulative {
                quantity: 401.0,
                price,
            };
            let prepared = seed.prepare(report, Arithmetic::Binary).unwrap().unwrap();
            assert_eq!(prepared.price(), reported);
        }
        let observed = seed
            .prepare_observed_average(
                401.0,
                None,
                Some(60321.0),
                Some(reported),
                Arithmetic::Binary,
            )
            .unwrap();
        assert_eq!(observed.delivery().unwrap().price(), reported);
    }

    #[test]
    fn a_derived_price_smaller_than_its_own_error_is_still_a_price() {
        let price = derived_price(1e-9, 1e12, 1.0, 1.0).unwrap();
        assert_eq!(price, 1e-9);
    }

    #[test]
    fn an_average_extends_the_quote_and_a_direct_price_leaves_it_unknown() {
        let seed = Cursor::seed(1.0, Some(100.0)).unwrap();
        let direct = seed
            .prepare_average(2.0, None, Some(112.0), Arithmetic::Binary)
            .unwrap()
            .unwrap();
        assert_eq!((direct.amount(), direct.price()), (1.0, 112.0));
        assert_eq!(direct.next(), Cursor::seed(2.0, None).unwrap());
        let average = Cursor::seed(2.0, Some(212.0))
            .unwrap()
            .prepare_average(3.0, Some(110.0), Some(999.0), Arithmetic::Binary)
            .unwrap()
            .unwrap();
        assert_eq!((average.amount(), average.price()), (1.0, 118.0));
        assert_eq!(average.next(), Cursor::seed(3.0, Some(330.0)).unwrap());
    }

    #[test]
    fn rounded_execution_keeps_unrounded_cumulative_quote_and_quantity() {
        let seed = Cursor::seed(1.0, Some(100.0)).unwrap();
        let raw = seed
            .prepare_average(1.4, Some(1000.1), None, Arithmetic::Binary)
            .unwrap()
            .unwrap();
        let rounded = raw.rounded(ExecutionRounding::Significant15).unwrap();
        assert_eq!((rounded.price(), rounded.amount()), (3250.35, 0.4));
        assert_eq!(rounded.next(), raw.next());
        assert_eq!(rounded.next().quantity(), 1.4);
        assert_eq!(rounded.next().value(), Some(1000.1 * 1.4));
    }

    #[test]
    fn an_unknown_quote_takes_the_average_and_other_rejections_use_no_fallback() {
        let missing = Cursor::seed(1.0, None).unwrap();
        let average = missing
            .prepare_average(2.0, Some(110.0), Some(100.0), Arithmetic::Binary)
            .unwrap()
            .unwrap();
        assert_eq!(
            (average.price(), average.next().value()),
            (110.0, Some(220.0))
        );
        for (average, fallback) in [(Some(0.0), Some(100.0)), (None, None)] {
            assert_eq!(
                missing.prepare_average(2.0, average, fallback, Arithmetic::Binary),
                Err(Rejection::Unpriced)
            );
        }
        let seed = Cursor::seed(1.0, Some(100.0)).unwrap();
        for average in [f64::NAN, f64::INFINITY, -1.0, 1e308] {
            assert!(
                seed.prepare_average(2.0, Some(average), Some(100.0), Arithmetic::Binary)
                    .is_err()
            );
        }
        assert!(
            seed.prepare_average(2.0, None, Some(f64::INFINITY), Arithmetic::Binary)
                .is_err()
        );
        assert_eq!(
            seed.prepare_average(1.0, Some(f64::NAN), None, Arithmetic::Binary),
            Ok(None)
        );
        assert_eq!(
            seed.prepare_average(0.5, Some(100.0), None, Arithmetic::Binary),
            Err(Rejection::QuantityRegressed)
        );
    }

    #[test]
    fn observed_progress_separates_delivery_position_and_display() {
        let observed = ObservedProgress::new(0.005, Some(0.006)).unwrap();
        let delivered = Cursor::seed(0.005, None).unwrap();
        let prepared = observed
            .prepare(delivered, Some(0.003), 59000.0)
            .unwrap()
            .unwrap();
        assert_eq!(prepared.delivery().amount(), 0.003);
        assert_eq!(prepared.delivery().next().quantity(), 0.006);
        assert_eq!(prepared.observed(), 0.006);
        assert_eq!(prepared.position_amount(), 0.006 - 0.005);

        let observed = ObservedProgress::new(0.006, Some(0.006)).unwrap();
        for invalid in [Some(0.0), Some(-0.001)] {
            assert!(matches!(
                observed.prepare(delivered, invalid, 59000.0),
                Ok(None) | Err(_)
            ));
        }
        let correction = observed.prepare(delivered, None, 59000.0).unwrap().unwrap();
        assert_eq!(correction.delivery().amount(), 0.006 - 0.005);
        assert_eq!(correction.position_amount(), 0.0);
        assert_eq!(
            observed.prepare(correction.delivery().next(), None, 59000.0),
            Ok(None)
        );

        let blind = ObservedProgress::new(0.010, Some(0.011)).unwrap();
        assert_eq!(
            blind
                .prepare(delivered, None, 59000.0)
                .unwrap()
                .unwrap()
                .delivery()
                .amount(),
            0.011 - 0.010
        );
        let late = ObservedProgress::new(0.010, Some(0.006)).unwrap();
        let fill = late
            .prepare(delivered, Some(0.001), 59000.0)
            .unwrap()
            .unwrap();
        assert_eq!(fill.observed(), 0.010);
        assert_eq!(fill.position_amount(), 0.0);
        assert_eq!(fill.delivery().next().quantity(), 0.006);
    }

    #[test]
    fn observed_missing_cumulative_checks_both_additions_and_invalid_prices() {
        let observed = ObservedProgress::new(10.0, None).unwrap();
        let delivered = Cursor::seed(4.0, None).unwrap();
        let fill = observed
            .prepare(delivered, Some(2.0), 100.0)
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                fill.observed(),
                fill.delivery().next().quantity(),
                fill.position_amount()
            ),
            (12.0, 6.0, 2.0)
        );
        assert_eq!(observed.prepare(delivered, None, 100.0), Ok(None));
        for bad in [-1.0, f64::NAN, f64::INFINITY] {
            assert!(observed.prepare(delivered, Some(2.0), bad).is_err());
        }
        let huge = Cursor::seed(f64::MAX, None).unwrap();
        assert_eq!(
            observed.prepare(huge, Some(f64::MAX), 100.0),
            Err(Rejection::NonFiniteArithmetic)
        );
        assert_eq!(
            ObservedProgress::new(f64::MAX, None).unwrap().prepare(
                delivered,
                Some(f64::MAX),
                100.0
            ),
            Err(Rejection::NonFiniteArithmetic)
        );
        for bad in [-1.0, f64::NAN, f64::INFINITY] {
            assert!(ObservedProgress::new(bad, None).is_err());
            assert!(ObservedProgress::new(0.0, Some(bad)).is_err());
        }
    }

    #[test]
    fn interval_union_delivers_late_uncovered_intervals_and_bridges_once() {
        let mut history = IntervalHistory::new(0.0, 500).unwrap();
        assert_eq!(interval_fill(&mut history, 6.0, 8.0), Some((100.0, 2.0)));
        assert_eq!(interval_fill(&mut history, 4.0, 6.0), Some((100.0, 2.0)));
        assert_eq!(interval_fill(&mut history, 5.0, 9.0), Some((100.0, 1.0)));
        assert_eq!(history.intervals, [(4.0, 9.0)]);
        assert_eq!(interval_fill(&mut history, 4.0, 9.0), None);
        assert_eq!(interval_fill(&mut history, 2.0, 4.0), Some((100.0, 2.0)));
        assert_eq!(history.intervals, [(2.0, 9.0)]);
        assert_eq!(history.floor, 0.0);
    }

    #[test]
    fn interval_proposals_have_no_effect_until_consuming_commit() {
        let mut history = IntervalHistory::new(0.0, 500).unwrap();
        {
            let _abandoned = history.prepare(uniform(0.0, 1.0, 100.0)).unwrap();
        }
        assert!(history.intervals.is_empty());
        assert_eq!(interval_fill(&mut history, 0.0, 1.0), Some((100.0, 1.0)));
        assert_eq!(interval_fill(&mut history, 0.0, 1.0), None);
    }

    #[test]
    fn interval_cap_merges_before_eviction_and_floor_only_suppresses_retired_quantity() {
        let mut history = IntervalHistory::new(1.0, 2).unwrap();
        assert_eq!(interval_fill(&mut history, 0.0, 2.0), Some((100.0, 1.0)));
        assert_eq!(interval_fill(&mut history, 4.0, 5.0), Some((100.0, 1.0)));
        assert_eq!(interval_fill(&mut history, 2.0, 4.0), Some((100.0, 2.0)));
        assert_eq!(
            history.floor, 1.0,
            "bridging must merge before cap eviction"
        );
        assert_eq!(history.intervals, [(1.0, 5.0)]);
        interval_fill(&mut history, 7.0, 8.0);
        interval_fill(&mut history, 10.0, 11.0);
        assert_eq!(history.floor, 5.0);
        assert_eq!(history.intervals, [(7.0, 8.0), (10.0, 11.0)]);
        assert_eq!(interval_fill(&mut history, 0.0, 5.0), None);
        assert_eq!(interval_fill(&mut history, 4.0, 6.0), Some((100.0, 1.0)));
        assert_eq!(history.intervals.len(), 2);

        let mut native_cap = IntervalHistory::new(0.0, 500).unwrap();
        for index in 0..501 {
            interval_fill(
                &mut native_cap,
                2.0 * index as f64,
                2.0 * index as f64 + 1.0,
            );
        }
        assert_eq!(native_cap.intervals.len(), 500);
        assert_eq!(native_cap.floor, 1.0);
    }

    #[test]
    fn aggregate_vwap_cannot_price_a_partially_overlapped_or_floor_clipped_subset() {
        let quote = |from, from_value, to, to_value| {
            PricedInterval::quotes(
                Cursor::seed(from, Some(from_value)).unwrap(),
                Cursor::seed(to, Some(to_value)).unwrap(),
                ExecutionRounding::Significant15,
            )
            .unwrap()
        };
        let mut history = IntervalHistory::new(0.0, 500).unwrap();
        interval_fill(&mut history, 6.0, 8.0);
        assert_eq!(
            history.prepare(quote(4.0, 400.0, 8.0, 1000.0)).unwrap_err(),
            Rejection::Unpriced
        );
        assert_eq!(history.intervals, [(6.0, 8.0)]);
        assert_eq!(interval_fill(&mut history, 4.0, 8.0), Some((100.0, 2.0)));
        assert!(
            history
                .prepare(quote(4.0, 400.0, 8.0, 1000.0))
                .unwrap()
                .commit()
                .is_none()
        );
        let mut history = IntervalHistory::new(2.0, 500).unwrap();
        assert_eq!(
            history.prepare(quote(0.0, 0.0, 4.0, 400.0)).unwrap_err(),
            Rejection::Unpriced
        );
        assert!(history.intervals.is_empty());
        let delivery = history
            .prepare(quote(2.0, 200.0, 4.0, 440.0))
            .unwrap()
            .commit()
            .unwrap();
        assert_eq!((delivery.price(), delivery.amount()), (120.0, 2.0));
    }

    #[test]
    fn interval_evidence_checks_products_values_division_and_exact_native_rounding() {
        let rounding = ExecutionRounding::Significant15;
        assert_eq!(scaled_quantity(0.3, 3.0, rounding), Ok(0.9));
        assert_eq!(
            scaled_quantity(f64::MAX, 10.0, rounding),
            Err(Rejection::NonFiniteArithmetic)
        );
        assert_eq!(
            Cursor::seed_with_average(30.0, None, Some(1e308)),
            Err(Rejection::NonFiniteArithmetic)
        );
        assert!(
            Cursor::seed(30.0, Some(3300.0))
                .unwrap()
                .direct_suffix(40.0, f64::MAX)
                .is_err()
        );
        assert_eq!(
            Cursor::seed(10.0, None).unwrap().direct_suffix(20.0, 100.0),
            Err(Rejection::Unpriced)
        );
        assert_eq!(
            Cursor::seed(10.0, Some(0.0))
                .unwrap()
                .direct_suffix(20.0, 100.0),
            Err(Rejection::Unpriced),
            "a zero quote is a missing one"
        );
        for invalid in [0.0, -1.0, 11.0, f64::INFINITY, f64::NAN] {
            assert!(QuantityInterval::suffix(10.0, invalid, rounding).is_err());
        }
        let from = Cursor::seed(0.0, None).unwrap();
        let to = Cursor::seed(f64::MIN_POSITIVE, Some(f64::MAX)).unwrap();
        assert!(PricedInterval::quotes(from, to, rounding).is_err());
        assert!(
            PricedInterval::quotes(
                Cursor::seed(1.0, None).unwrap(),
                Cursor::seed(2.0, Some(100.0)).unwrap(),
                rounding
            )
            .is_err()
        );
        let mut history = IntervalHistory::new(0.0, 500).unwrap();
        let interval = QuantityInterval::suffix(0.3, 0.1, rounding).unwrap();
        let delivery = history
            .prepare(PricedInterval::uniform(interval, 1.2345678901234567, rounding).unwrap())
            .unwrap()
            .commit()
            .unwrap();
        assert_eq!(
            (delivery.price(), delivery.amount()),
            (1.23456789012346, 0.1)
        );
        for bad in [0.0, -1.0, f64::INFINITY, f64::NAN] {
            assert!(
                PricedInterval::uniform(QuantityInterval::new(0.0, 1.0).unwrap(), bad, rounding)
                    .is_err()
            );
        }
        assert!(IntervalHistory::new(0.0, 0).is_err());
        assert!(IntervalHistory::new(f64::NAN, 500).is_err());
    }

    #[test]
    fn quote_enrichment_fills_only_missing_evidence_at_the_same_quantity() {
        let delivered = Cursor::seed(10.0, None).unwrap();
        let correction = Cursor::seed(10.0, Some(1000.0)).unwrap();
        assert_eq!(delivered.enrich_quote(correction), Some(correction));
        assert_eq!(
            correction.enrich_quote(Cursor::seed(10.0, Some(1100.0)).unwrap()),
            None
        );
        assert_eq!(
            delivered.enrich_quote(Cursor::seed(20.0, Some(2000.0)).unwrap()),
            None
        );
        assert_eq!(
            delivered.enrich_quote(Cursor::seed(5.0, Some(500.0)).unwrap()),
            None
        );
        assert_eq!(delivered.enrich_quote(delivered), None);
        // A zero quote is a missing one: it can be filled in, and fills nothing in.
        let zero = Cursor::seed(10.0, Some(0.0)).unwrap();
        assert_eq!(zero.enrich_quote(correction), Some(correction));
        assert_eq!(delivered.enrich_quote(zero), None);
        assert_eq!(
            Cursor::default()
                .enrich_quote(Cursor::seed(0.0, Some(0.0)).unwrap())
                .unwrap()
                .quantity(),
            0.0
        );
    }

    fn cumulative(quantity: f64, value: Option<f64>, fallback: Option<f64>) -> Report {
        Report::Cumulative {
            quantity,
            price: CumulativePrice::Value {
                cumulative: value,
                fallback,
            },
        }
    }

    #[test]
    fn unpriced_preparation_cannot_consume_corrected_quantity() {
        let cursor = Cursor::default();
        assert_eq!(
            cursor.prepare(cumulative(0.4, Some(0.0), None), Arithmetic::DecimalRounded),
            Err(Rejection::Unpriced)
        );
        let first = cursor
            .prepare(
                cumulative(0.4, Some(40.0), None),
                Arithmetic::DecimalRounded,
            )
            .unwrap()
            .unwrap();
        assert_eq!((first.price(), first.amount()), (100.0, 0.4));
        let second = first
            .next()
            .prepare(
                cumulative(1.0, Some(106.0), None),
                Arithmetic::DecimalRounded,
            )
            .unwrap()
            .unwrap();
        assert_eq!((second.price(), second.amount()), (110.0, 0.6));
        assert_eq!(
            first
                .next()
                .prepare(cumulative(0.4, Some(40.0), None), Arithmetic::Binary),
            Ok(None)
        );
    }

    #[test]
    fn missing_quote_is_not_a_zero_prefix() {
        let cursor = Cursor::seed(0.4, None).unwrap();
        assert_eq!(
            cursor.prepare(cumulative(1.0, Some(106.0), None), Arithmetic::Binary),
            Err(Rejection::Unpriced)
        );
        let fill = cursor
            .prepare(
                cumulative(1.0, Some(106.0), Some(110.0)),
                Arithmetic::DecimalRounded,
            )
            .unwrap()
            .unwrap();
        assert_eq!((fill.price(), fill.amount()), (110.0, 0.6));
    }

    #[test]
    fn a_zero_quote_of_a_filled_quantity_is_unknown() {
        assert_eq!(
            Cursor::seed_with_average(0.4, None, Some(0.0)),
            Cursor::seed(0.4, None)
        );
        assert_eq!(Cursor::seed(0.4, None), Cursor::seed(0.4, Some(0.0)));
        assert_eq!(Cursor::seed(0.0, Some(0.0)).unwrap().value(), Some(0.0));
        // 106 for the whole order, after a report that gave its first part no value.
        let zero = Cursor::default()
            .prepare(
                cumulative(0.4, Some(0.0), Some(100.0)),
                Arithmetic::DecimalRounded,
            )
            .unwrap()
            .unwrap();
        assert_eq!((zero.price(), zero.next().value()), (100.0, None));
        let next = zero
            .next()
            .prepare(
                cumulative(1.0, Some(106.0), Some(106.0)),
                Arithmetic::DecimalRounded,
            )
            .unwrap()
            .unwrap();
        assert_eq!((next.price(), next.next().value()), (106.0, Some(106.0)));
        assert_eq!(
            Cursor::seed(0.4, Some(40.0)).unwrap().prepare(
                cumulative(0.5, Some(-1.0), Some(106.0)),
                Arithmetic::DecimalRounded
            ),
            Err(Rejection::ValueRegressed)
        );
    }

    #[test]
    fn direct_late_amount_keeps_the_anchor_and_its_quote_bound_together() {
        let cursor = Cursor::seed(0.8, Some(80.0)).unwrap();
        let late = cursor
            .prepare(
                Report::Last {
                    amount: 0.4,
                    cumulative: Some(0.4),
                    price: 99.0,
                },
                Arithmetic::Binary,
            )
            .unwrap()
            .unwrap();
        assert_eq!(late.amount(), 0.4);
        assert_eq!(late.next(), cursor);
        let higher = late
            .next()
            .prepare(
                Report::Last {
                    amount: 0.2,
                    cumulative: Some(1.0),
                    price: 99.0,
                },
                Arithmetic::Binary,
            )
            .unwrap()
            .unwrap();
        assert_eq!(higher.next(), Cursor::seed(1.0, None).unwrap());
        let unanchored = higher
            .next()
            .prepare(
                Report::Last {
                    amount: 0.25,
                    cumulative: None,
                    price: 99.0,
                },
                Arithmetic::Binary,
            )
            .unwrap()
            .unwrap();
        assert_eq!(unanchored.next().quantity(), 1.25);
    }

    #[test]
    fn bad_seed_and_derived_arithmetic_never_become_empty_history() {
        for bad in [-1.0, f64::NAN, f64::INFINITY] {
            assert!(Cursor::seed(bad, None).is_err());
            assert!(Cursor::seed(1.0, Some(bad)).is_err());
        }
        assert_eq!(
            Cursor::seed_with_average(2.0, None, Some(f64::MAX)),
            Err(Rejection::NonFiniteArithmetic)
        );
        let cursor = Cursor::seed(f64::MAX, None).unwrap();
        assert_eq!(
            cursor.prepare(
                Report::Last {
                    amount: f64::MAX,
                    cumulative: None,
                    price: 1.0
                },
                Arithmetic::Binary
            ),
            Err(Rejection::NonFiniteArithmetic)
        );
        assert_eq!(
            Cursor::default().prepare(
                cumulative(f64::MIN_POSITIVE, Some(f64::MAX), None),
                Arithmetic::Binary
            ),
            Err(Rejection::NonFiniteArithmetic)
        );
        assert_eq!(
            Cursor::default().prepare(
                cumulative(f64::from_bits(1), Some(1.0), None),
                Arithmetic::DecimalRounded
            ),
            Err(Rejection::NonFiniteArithmetic)
        );
    }

    #[test]
    fn regression_rejection_does_not_replace_a_valid_cursor() {
        let cursor = Cursor::seed(0.4, Some(40.0)).unwrap();
        assert_eq!(
            cursor.prepare(
                cumulative(0.5, Some(20.0), Some(100.0)),
                Arithmetic::DecimalRounded
            ),
            Err(Rejection::ValueRegressed)
        );
        assert_eq!(
            cursor.prepare(
                cumulative(0.3, Some(30.0), Some(100.0)),
                Arithmetic::DecimalRounded
            ),
            Err(Rejection::QuantityRegressed)
        );
        assert_eq!(
            cursor.merge_seed(Cursor::seed(0.3, Some(30.0)).unwrap()),
            cursor
        );
        assert_eq!(Cursor::seed(0.4, None).unwrap().merge_seed(cursor), cursor);
    }

    #[test]
    fn price_and_quantity_are_validated_before_native_dedup_can_commit() {
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(
                Cursor::default()
                    .prepare(
                        Report::Last {
                            amount: 0.4,
                            cumulative: Some(0.4),
                            price: bad
                        },
                        Arithmetic::Binary
                    )
                    .is_err()
            );
            assert!(
                Cursor::default()
                    .prepare(
                        Report::Cumulative {
                            quantity: 0.4,
                            price: CumulativePrice::Direct(bad)
                        },
                        Arithmetic::Binary
                    )
                    .is_err()
            );
        }
        let binary = Cursor::seed(0.2, None)
            .unwrap()
            .prepare(
                Report::Cumulative {
                    quantity: 0.3,
                    price: CumulativePrice::Direct(99.0),
                },
                Arithmetic::Binary,
            )
            .unwrap()
            .unwrap();
        let decimal = Cursor::seed(0.2, None)
            .unwrap()
            .prepare(
                Report::Cumulative {
                    quantity: 0.3,
                    price: CumulativePrice::Direct(99.0),
                },
                Arithmetic::DecimalRounded,
            )
            .unwrap()
            .unwrap();
        assert_eq!(binary.amount(), 0.3 - 0.2);
        assert_eq!(decimal.amount(), 0.1);
    }
}
