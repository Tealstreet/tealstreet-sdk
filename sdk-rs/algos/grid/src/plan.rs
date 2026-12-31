//! The start plan: level prices, the equal level size and the one stop price, or the
//! reason a grid cannot start.

use crate::rounding::{Round, from_steps, steps, to_step};
use safe_cex_engine::order_minimum::{HYPERLIQUID_PARTIAL_STOP, PartialStopMinimum};
use serde::{Deserialize, Serialize};

pub const MIN_GRID_LEVELS: u32 = 2;
/// Pause, stop and drain cancel at most two orders per level, which fits the box's
/// 128 write burst.
pub const MAX_GRID_LEVELS: u32 = 50;
/// A partly filled level holds its remainder, that order's own stop and one closing order.
pub const ORDERS_PER_LEVEL: u32 = 3;
/// The levels share one stop. While a new one takes over there are two, or for a moment more.
pub const SHARED_STOPS: u32 = 4;
/// The least gap between the stop and the estimated liquidation price, as a fraction of the
/// stop price (lead, 2026-12-28). Funding and fees move the estimate, and the stop fills at
/// market. To be revisited after real fills.
pub const LIQUIDATION_GAP: f64 = 0.005;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GridSide {
    Long,
    Short,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Spacing {
    Arithmetic,
    Geometric,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct GridParams {
    pub side: GridSide,
    /// The lowest and highest opening levels. Both ends of the range hold a level.
    pub lower: f64,
    pub upper: f64,
    pub levels: u32,
    pub spacing: Spacing,
    /// Total opening size in order units.
    pub size: f64,
    /// In the quote currency.
    pub max_loss: f64,
}

/// What the venue accepts on this market. Linear perps only.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct MarketRules {
    pub price_tick: f64,
    /// The most significant digits a price may carry (5 on Hyperliquid). The published
    /// tick follows the current price, so a level a power of ten above it needs a coarser
    /// one. A whole number is always accepted.
    pub price_digits: Option<u32>,
    pub amount_step: f64,
    /// In order units; 0 when the venue has none.
    pub min_amount: f64,
    /// In quote currency. 0 means unknown and refuses the start: without it a stop too small
    /// to work could not be told from a good one.
    pub min_notional: f64,
    /// Base per order unit.
    pub contract_size: f64,
}

impl MarketRules {
    fn price(&self, value: f64, round: Round) -> f64 {
        let step = self.price_digits.map_or(self.price_tick, |digits| {
            let place = value.log10().floor() as i32 + 1 - digits as i32;
            self.price_tick.max(10f64.powi(place).min(1.0))
        });
        to_step(value, step, round)
    }

    /// The smallest order worth `value` at `price`.
    fn least(&self, value: f64, price: f64) -> f64 {
        let least = self.min_amount.max(value / (price * self.contract_size));
        to_step(least, self.amount_step, Round::Up).max(self.amount_step)
    }

    pub(crate) fn least_order(&self, price: f64) -> f64 {
        self.least(self.min_notional, price)
    }

    /// The smallest stop that is sure to work when it fires. Its value at the trigger is the
    /// engine's own number, so a grid never sends one the engine refuses (lead, 2026-12-31).
    pub(crate) fn least_stop(&self, side: GridSide, stop_price: f64) -> f64 {
        let minimum = PartialStopMinimum {
            value: self.min_notional,
            ..HYPERLIQUID_PARTIAL_STOP
        };
        self.least(minimum.at_trigger(side == GridSide::Long), stop_price)
    }

    fn valid(&self) -> bool {
        positive(self.price_tick)
            && positive(self.amount_step)
            && positive(self.contract_size)
            // An f64 holds 17 significant digits.
            && self.price_digits.is_none_or(|digits| (1..=17).contains(&digits))
            && not_negative(self.min_amount)
            && positive(self.min_notional)
    }
}

/// Estimated rates as fractions of notional, every fee the user pays included (a builder
/// fee too). A rebate counts as zero.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Fees {
    pub maker: f64,
    pub taker: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Margin {
    Isolated {
        leverage: f64,
    },
    /// Account equity left for this symbol, after what other positions must maintain.
    Cross {
        equity: f64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlanContext {
    pub market: MarketRules,
    pub fees: Fees,
    pub margin: Margin,
    /// Maintenance margin as a fraction of notional, for the whole grid's notional.
    pub maintenance_rate: f64,
    /// Orders the venue still allows after the user's own open orders. `None` when the
    /// venue has no limit.
    pub open_orders_left: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct GridLevel {
    pub open: f64,
    /// Where the reduce-only close goes once the level fills: one spacing in profit.
    pub close: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GridPlan {
    pub side: GridSide,
    /// Lowest price first.
    pub levels: Vec<GridLevel>,
    /// Every level's size after rounding down to the lot.
    pub level_size: f64,
    /// Quote value with every level filled.
    pub notional: f64,
    /// Every level's attached stop. The loss here, fees included, is within `max_loss`
    /// with every level filled.
    pub stop_price: f64,
    /// `None` when no price liquidates the grid. An estimate: from live equity on cross
    /// margin with every level filled. On isolated margin, with only the outermost level
    /// filled (a long's highest, a short's lowest), the worst of any set of fills.
    pub liquidation_price: Option<f64>,
    /// Whole spacings the range has moved in the grid's favour since the start.
    pub shift: u32,
}

/// The part of [`PlanContext`] a grid keeps using after it is planned.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Terms {
    pub market: MarketRules,
    pub fees: Fees,
}

impl PlanContext {
    pub fn terms(&self) -> Terms {
        Terms {
            market: self.market,
            fees: self.fees,
        }
    }
}

/// The market a level is checked against before it is sent.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quote {
    pub bid: f64,
    pub ask: f64,
    pub mark: f64,
}

impl GridPlan {
    /// The inventory ceiling.
    pub fn total_size(&self) -> f64 {
        self.level_size * self.levels.len() as f64
    }

    /// Both plans place the same orders. The host compares its fresh plan with the one the
    /// user confirmed this way, because the liquidation estimate moves with live equity.
    pub fn same_orders(&self, other: &Self) -> bool {
        self.side == other.side
            && self.levels == other.levels
            && self.level_size == other.level_size
            && self.stop_price == other.stop_price
            && self.shift == other.shift
    }

    /// Whether a level at `open` can rest now: on the passive side of the book, with mark
    /// not already at the stop. A stop that is already triggered would close the fill at
    /// once.
    pub fn may_rest(&self, open: f64, quote: Quote) -> bool {
        match self.side {
            GridSide::Long => {
                positive(quote.ask) && open < quote.ask && quote.mark > self.stop_price
            }
            GridSide::Short => {
                positive(quote.bid) && open > quote.bid && quote.mark < self.stop_price
            }
        }
    }
}

/// Why a grid cannot start with these numbers. The runtime adds the refusals that depend
/// on the account's live state (an open position, another algo on the symbol).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StartRefusal {
    /// Not a finite positive number, or `lower` is not below `upper`.
    InvalidRange,
    InvalidSize,
    InvalidMaxLoss,
    /// The venue or account facts are unusable, so nothing can be estimated.
    InvalidMarket,
    /// `most` is what the grid's cap and the venue's open-order limit allow. It can be
    /// below [`MIN_GRID_LEVELS`], when no grid fits.
    LevelCount {
        most: u32,
    },
    /// Two levels round to the same price.
    LevelsTooClose,
    /// A short grid's lowest closing price would be zero or below.
    NoRoomToClose,
    /// Some planned order, a close or a stop included, is worth less than the venue
    /// accepts. `level_minimum` is the least size per level at these prices. `most_levels`
    /// is the largest count that starts with everything else unchanged, or 0 for none.
    BelowMinimum {
        level_minimum: f64,
        most_levels: u32,
    },
    /// One spacing does not cover the fees of a round trip.
    SpacingBelowFees,
    /// The loss limit is reached before the last level fills.
    StopInsideRange {
        stop_price: f64,
    },
    /// The full grid cannot lose this much before price reaches zero.
    MaxLossUnreachable,
    /// The stop is past the estimated liquidation price, or within [`LIQUIDATION_GAP`] of it.
    StopTooCloseToLiquidation {
        stop_price: f64,
        liquidation_price: f64,
    },
}

/// What the trader reads.
impl std::fmt::Display for StartRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRange => {
                f.write_str("The lowest price must be above zero and below the highest price.")
            }
            Self::InvalidSize => f.write_str("Enter a size above zero."),
            Self::InvalidMaxLoss => f.write_str("Enter a max loss above zero."),
            Self::InvalidMarket => {
                f.write_str("This market’s details aren’t available. Try again in a moment.")
            }
            Self::LevelCount { most } if *most < MIN_GRID_LEVELS => f.write_str(
                "You have too many open orders for a grid. Cancel some and try again.",
            ),
            Self::LevelCount { most } if *most < MAX_GRID_LEVELS => write!(
                f,
                "Choose between {MIN_GRID_LEVELS} and {most} levels. Your open orders count towards the exchange’s limit."
            ),
            Self::LevelCount { most } => {
                write!(f, "Choose between {MIN_GRID_LEVELS} and {most} levels.")
            }
            Self::LevelsTooClose => f.write_str(
                "The levels are too close together. Use fewer levels or a wider range.",
            ),
            Self::NoRoomToClose => f.write_str(
                "The lowest closing price would be zero or below. Use a higher range or more levels.",
            ),
            Self::BelowMinimum {
                level_minimum,
                most_levels,
            } => {
                write!(
                    f,
                    "Each level is below the exchange’s minimum order. The least size per level here is {level_minimum}. "
                )?;
                match most_levels {
                    0 => f.write_str("Use a larger size."),
                    most => write!(f, "Use a larger size, or at most {most} levels."),
                }
            }
            Self::SpacingBelowFees => f.write_str(
                "The gap between levels doesn’t cover the fees. Use fewer levels or a wider range.",
            ),
            Self::StopInsideRange { stop_price } => write!(
                f,
                "The max loss would be reached at {stop_price}, inside the range. Use a smaller size or a larger max loss."
            ),
            Self::MaxLossUnreachable => f.write_str(
                "This grid can’t lose that much, so it would have no stop price. Use a smaller max loss.",
            ),
            Self::StopTooCloseToLiquidation { stop_price, .. } => write!(
                f,
                "The stop at {stop_price} is past the estimated liquidation price or too close to it. Use a smaller max loss."
            ),
        }
    }
}

pub(crate) fn positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

fn not_negative(value: f64) -> bool {
    value.is_finite() && value >= 0.0
}

pub fn plan(params: &GridParams, context: &PlanContext) -> Result<GridPlan, StartRefusal> {
    if !(positive(params.lower) && positive(params.upper) && params.lower < params.upper) {
        return Err(StartRefusal::InvalidRange);
    }
    if !positive(params.size) {
        return Err(StartRefusal::InvalidSize);
    }
    if !positive(params.max_loss) {
        return Err(StartRefusal::InvalidMaxLoss);
    }
    let most = context.open_orders_left.map_or(MAX_GRID_LEVELS, |left| {
        (left.saturating_sub(SHARED_STOPS) / ORDERS_PER_LEVEL).min(MAX_GRID_LEVELS)
    });
    if !(MIN_GRID_LEVELS..=MAX_GRID_LEVELS).contains(&params.levels) || params.levels > most {
        return Err(StartRefusal::LevelCount { most });
    }
    let total_lots = steps(params.size, context.market.amount_step, Round::Down);
    let try_levels = |levels| {
        build(&GridParams { levels, ..*params }, context, 0, |_| {
            total_lots
        })
    };
    match try_levels(params.levels) {
        Err(StartRefusal::BelowMinimum { level_minimum, .. }) => Err(StartRefusal::BelowMinimum {
            level_minimum,
            // Tried rather than divided out: the count moves a short's lowest close and
            // the stop, which decide the minimum.
            most_levels: (MIN_GRID_LEVELS..params.levels)
                .rev()
                .find(|&levels| try_levels(levels).is_ok())
                .unwrap_or(0),
        }),
        result => result,
    }
}

/// The open price of level `index` counted from `lower`, before rounding. Indexes outside
/// `0..levels` continue the grid beyond the range.
pub(crate) fn raw_price(params: &GridParams, index: f64) -> f64 {
    let share = index / f64::from(params.levels - 1);
    match params.spacing {
        Spacing::Arithmetic => params.lower + (params.upper - params.lower) * share,
        Spacing::Geometric => params.lower * (params.upper / params.lower).powf(share),
    }
}

/// Plans the range `shift` spacings from the start. `total_lots` gives the whole grid's
/// size in lots from the sum of its level prices.
pub(crate) fn build(
    params: &GridParams,
    context: &PlanContext,
    shift: u32,
    total_lots: impl Fn(f64) -> f64,
) -> Result<GridPlan, StartRefusal> {
    let PlanContext {
        market,
        fees,
        margin,
        maintenance_rate,
        ..
    } = *context;
    let margin_valid = match margin {
        Margin::Isolated { leverage } => positive(leverage),
        Margin::Cross { equity } => positive(equity),
    };
    let rate = |value: f64| value.is_finite() && value < 1.0;
    if !(market.valid()
        && margin_valid
        && rate(fees.maker)
        && rate(fees.taker)
        && not_negative(maintenance_rate)
        && maintenance_rate < 1.0)
    {
        return Err(StartRefusal::InvalidMarket);
    }
    let (maker, taker) = (fees.maker.max(0.0), fees.taker.max(0.0));
    let long = params.side == GridSide::Long;
    let count = f64::from(params.levels);
    let offset = if long {
        f64::from(shift)
    } else {
        -f64::from(shift)
    };

    // One price more than there are levels: the last close sits one spacing past the range.
    let first = if long { 0.0 } else { -1.0 };
    let raw: Vec<f64> = (0..=params.levels)
        .map(|index| raw_price(params, offset + first + f64::from(index)))
        .collect();
    if !positive(raw[0]) {
        return Err(StartRefusal::NoRoomToClose);
    }
    let prices: Vec<f64> = raw
        .iter()
        .map(|price| market.price(*price, Round::Nearest))
        .collect();
    if !positive(prices[0]) {
        return Err(StartRefusal::NoRoomToClose);
    }
    if prices.iter().any(|price| !price.is_finite()) {
        return Err(StartRefusal::InvalidRange);
    }
    if prices.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err(StartRefusal::LevelsTooClose);
    }
    let levels: Vec<GridLevel> = prices
        .windows(2)
        .map(|pair| {
            let (open, close) = if long {
                (pair[0], pair[1])
            } else {
                (pair[1], pair[0])
            };
            GridLevel { open, close }
        })
        .collect();

    let lowest = levels[0].open;
    let price_sum: f64 = levels.iter().map(|level| level.open).sum();
    let level_lots = (total_lots(price_sum) / count).floor();
    // The order worth the least decides the minimum, and no reduce-only exemption is
    // assumed. `prices[0]` is a short's lowest close or a long's lowest open.
    let meets_minimum = |least: f64| {
        let minimum = steps(least, market.amount_step, Round::Nearest);
        if level_lots >= minimum {
            Ok(())
        } else {
            Err(StartRefusal::BelowMinimum {
                level_minimum: from_steps(minimum, market.amount_step),
                most_levels: 0,
            })
        }
    };
    meets_minimum(market.least_order(prices[0]))?;
    let level_size = from_steps(level_lots, market.amount_step);

    // Opens are post-only and closes rest one spacing away, so a normal round trip pays
    // the maker rate twice.
    if levels
        .iter()
        .any(|level| (level.close - level.open).abs() <= maker * (level.close + level.open))
    {
        return Err(StartRefusal::SpacingBelowFees);
    }

    // With every level filled, for a long:
    //   loss(p) = notional - base * p + maker * notional + taker * base * p
    // and the stop is where that reaches the limit. A short mirrors it.
    let base = level_size * market.contract_size * count;
    let notional = level_size * market.contract_size * price_sum;
    if !(base.is_finite() && notional.is_finite()) {
        return Err(StartRefusal::InvalidSize);
    }
    let entry_fees = maker * notional;
    let exact_stop = if long {
        (notional + entry_fees - params.max_loss) / (base * (1.0 - taker))
    } else {
        (notional - entry_fees + params.max_loss) / (base * (1.0 + taker))
    };
    // Only a long gets here: a short's fees stay below its notional.
    if exact_stop <= 0.0 {
        return Err(StartRefusal::MaxLossUnreachable);
    }
    // Rounded towards the market, so the loss at the stop stays within the limit.
    let stop_price = market.price(exact_stop, if long { Round::Up } else { Round::Down });
    let inside = if long {
        stop_price >= lowest
    } else {
        stop_price <= levels[levels.len() - 1].open
    };
    if inside {
        return Err(StartRefusal::StopInsideRange { stop_price });
    }

    // The stop of every filled level must fire before liquidation, whichever levels are
    // filled: a pause or a lost host can leave any of them without the rest.
    //   Cross: each filled level adds its own loss at the stop against one fixed equity,
    //   so the full grid is the worst case.
    //   Isolated: each level brings its own margin, so what counts is the average entry,
    //   and a long's highest open (a short's lowest) alone is the worst of any set.
    let (value, amount, collateral) = match margin {
        Margin::Cross { equity } => (notional, base, equity),
        Margin::Isolated { leverage } => {
            let outermost = if long {
                levels[levels.len() - 1]
            } else {
                levels[0]
            };
            let amount = level_size * market.contract_size;
            let value = amount * outermost.open;
            (value, amount, value / leverage)
        }
    };
    let collateral = collateral - maker * value;
    let liquidation = if long {
        (value - collateral) / (amount * (1.0 - maintenance_rate))
    } else {
        (value + collateral) / (amount * (1.0 + maintenance_rate))
    };
    let liquidation_price = if long {
        positive(liquidation).then_some(liquidation)
    } else {
        // At or below zero the entry fees alone use up the collateral.
        Some(liquidation.max(0.0))
    };
    if let Some(liquidation_price) = liquidation_price
        && (if long {
            stop_price * (1.0 - LIQUIDATION_GAP) < liquidation_price
        } else {
            stop_price * (1.0 + LIQUIDATION_GAP) > liquidation_price
        })
    {
        return Err(StartRefusal::StopTooCloseToLiquidation {
            stop_price,
            liquidation_price,
        });
    }

    meets_minimum(market.least_stop(params.side, stop_price))?;

    Ok(GridPlan {
        side: params.side,
        levels,
        level_size,
        notional,
        stop_price,
        liquidation_price,
        shift,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a stop must be worth at its trigger for a minimum of $10, as the engine has it.
    #[test]
    fn a_stop_keeps_the_engines_minimum() {
        let market = MarketRules {
            price_tick: 0.01,
            price_digits: Some(5),
            amount_step: 0.0001,
            min_amount: 0.0,
            min_notional: 10.0,
            contract_size: 1.0,
        };
        for (side, worth) in [(GridSide::Long, 11.12), (GridSide::Short, 10.10)] {
            let falls = side == GridSide::Long;
            assert_eq!(HYPERLIQUID_PARTIAL_STOP.at_trigger(falls), worth);
            assert!((market.least_stop(side, 1.0) - worth).abs() < 1e-9);
        }
    }
}
